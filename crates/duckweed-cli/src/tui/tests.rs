//! Unit tests for the TUI, moved out of the old monolithic `tui.rs` unchanged.

use super::status;
use super::*;
use duckweed_core::memory::{MemoryEntry, MemoryScope};
use duckweed_core::session::StoredUsage;
use harness_llm::Message;
use std::sync::Mutex;

/// `DUCKWEED_SESSION_DIR` is process-wide, so session tests must not run
/// concurrently with each other.
static SESSION_ENV_LOCK: Mutex<()> = Mutex::new(());
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;

fn partial_empty() -> PartialConfig {
    PartialConfig {
        api_format: None,
        base_url: None,
        api_key: None,
        model: None,
        system: None,
        max_tokens: None,
        thinking: None,
        model_windows: Default::default(),
    }
}

fn partial_complete() -> PartialConfig {
    PartialConfig {
        api_format: Some(ApiFormat::OpenAiChat),
        base_url: Some("http://127.0.0.1:1/v1".into()),
        api_key: Some("test".into()),
        model: Some("mock-model".into()),
        system: None,
        max_tokens: None,
        thinking: None,
        model_windows: Default::default(),
    }
}

fn partial_missing_model() -> PartialConfig {
    PartialConfig {
        api_format: Some(ApiFormat::OpenAiChat),
        base_url: Some("http://127.0.0.1:1/v1".into()),
        api_key: Some("test".into()),
        model: None,
        system: None,
        max_tokens: None,
        thinking: None,
        model_windows: Default::default(),
    }
}

fn draw_text(app: &mut App) -> String {
    draw_text_with_width(app, 100)
}

fn draw_text_with_width(app: &mut App, width: u16) -> String {
    let backend = TestBackend::new(width, 28);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| app.draw(frame)).expect("draw");
    let buffer = terminal.backend().buffer();
    let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// Render one frame and keep the rows, so tests can check screen columns.
fn draw_rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| app.draw(frame)).expect("draw");
    let buffer = terminal.backend().buffer();
    let cells: Vec<String> = buffer
        .content()
        .iter()
        .map(|cell| cell.symbol().to_string())
        .collect();
    cells
        .chunks(width as usize)
        .map(|row| row.concat())
        .collect()
}

/// The transient notice as plain text (empty when none is showing).
fn notice_text(app: &App) -> String {
    app.notice
        .as_ref()
        .map(|notice| notice.text.clone())
        .unwrap_or_default()
}

#[test]
fn search_panel_cycles_the_provider_and_collects_keys() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    let panel = app.action_panel.expect("panel");
    assert_eq!(panel.kind, settings::PanelKind::Search);
    let rows = app.action_panel_rows();
    assert!(rows[0].0.contains("服务"), "{rows:?}");
    assert!(rows[1].0.contains("DeepSeek Key"), "{rows:?}");
    assert!(rows[2].0.contains("Brave Key"), "{rows:?}");
    assert!(rows[3].0.contains("FOFA Key"), "{rows:?}");

    // Row 0: Enter cycles auto → deepseek.
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert_eq!(
        app.services().search.get().provider.as_deref(),
        Some("deepseek")
    );

    // Row 1: Enter asks for the key in the input box; Enter saves it.
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
        .expect("down");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app.pending_input.is_some(), "the panel asks for the key");
    app.input.insert_str("sk-test-secret-7777");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("save");
    assert!(app.pending_input.is_none());
    assert_eq!(
        app.services().search.get().deepseek_api_key.as_deref(),
        Some("sk-test-secret-7777")
    );

    // `d` on the key row deletes it again.
    app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE), &tx)
        .expect("delete");
    assert!(app.services().search.get().deepseek_api_key.is_none());

    // Row 3 asks for the FOFA key in the same way.
    for _ in 0..2 {
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
            .expect("down");
    }
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(
        app.pending_input_is_secret(),
        "the FOFA key must be typed as a secret"
    );
    app.input.insert_str("fofa-key-123456");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("save");
    assert_eq!(
        app.services().search.get().fofa_api_key.as_deref(),
        Some("fofa-key-123456")
    );

    // Esc closes the panel.
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.action_panel.is_none());
}

#[test]
fn search_panel_esc_cancels_a_pending_key() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
        .expect("down");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app.pending_input.is_some());
    app.input.insert_str("half-typed");
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.pending_input.is_none(), "Esc cancels the prompt");
    assert!(app.services().search.get().deepseek_api_key.is_none());
    assert_eq!(app.input.text(), "");
}

#[test]
fn a_pending_secret_is_echoed_as_bullets() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
        .expect("down");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    app.input.insert_str("sk-super-secret-9999");
    let text = draw_text_with_width(&mut app, 120);
    assert!(!text.contains("sk-super-secret-9999"), "{text}");
    assert!(text.contains('•'), "the key must be masked: {text}");
    // The rest of the UI still renders normally.
    assert!(text.contains("网页搜索"), "{text}");
}

#[test]
fn the_input_box_shows_what_a_panel_is_waiting_for() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
        .expect("down");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app.pending_input.is_some());
    let text = draw_text_with_width(&mut app, 100);
    assert!(text.contains("DeepSeekAPIKey"), "{text}");
    assert!(text.contains("Enter保存"), "{text}");
}

#[test]
fn the_search_panel_renders_inside_its_box() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    let text = draw_text_with_width(&mut app, 100);
    assert!(text.contains("网页搜索"), "{text}");
    assert!(text.contains("DeepSeek"), "{text}");
    assert!(text.contains("试搜一次"), "{text}");
}

#[test]
fn paste_reaches_the_input_box_a_panel_asked_for() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_mcp(&mut app, mcp_hub_with_project_server());
    app.handle_command("/mcp", &tx);
    assert_eq!(app.mcp_panel, Some(0));

    // A list that waits for a choice owns the keyboard: no text lands.
    app.on_paste("demo https://example.com/mcp".to_string());
    assert_eq!(app.input.text(), "");
    assert!(
        notice_text(&app).contains("不接受粘贴"),
        "{}",
        notice_text(&app)
    );

    // `a` opens the same box a typed character would reach.
    app.on_key(key(KeyCode::Char('a')), &tx).expect("a");
    assert!(app.pending_input.is_some());
    app.on_paste("demo https://example.com/mcp\n".to_string());
    assert_eq!(app.input.text(), "demo https://example.com/mcp");
    assert!(
        notice_text(&app).contains("Enter 保存"),
        "{}",
        notice_text(&app)
    );

    // Esc cancels the value and leaves the list on screen.
    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(app.pending_input.is_none());
    assert_eq!(app.input.text(), "");
    assert_eq!(app.mcp_panel, Some(0));
}

#[test]
fn paste_reaches_the_setup_text_steps() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = App::new(partial_empty()).expect("app");

    // The first screen only picks a protocol: there is no text field yet.
    app.on_paste("https://example.com".to_string());
    assert!(app.setup.as_ref().expect("setup").base_url.is_empty());
    assert!(
        notice_text(&app).contains("不接受粘贴"),
        "{}",
        notice_text(&app)
    );

    // Base URL and API key take the block like typed characters do.
    goto_custom_base_url(&mut app, &tx);
    app.on_paste("https://example.com/v1\n".to_string());
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.base_url.text(), "https://example.com/v1");
    assert!(
        notice_text(&app).contains("Enter 继续"),
        "{}",
        notice_text(&app)
    );

    app.on_key(key(KeyCode::Enter), &tx).expect("base url");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::ApiKey);
    app.on_paste("sk-pasted-key".to_string());
    assert_eq!(
        app.setup.as_ref().expect("setup").api_key.text(),
        "sk-pasted-key"
    );
}

#[test]
fn paste_reaches_the_subagent_reply_draft() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    let (message, _child_rx) = started_msg("1-1", "recon");
    feed(&mut app, message);
    app.subagent_panel = Some(0);

    // Navigation only: the panel is not the input box.
    app.on_paste("先看 10.0.0.0/8".to_string());
    assert_eq!(app.input.text(), "");
    assert!(
        notice_text(&app).contains("不接受粘贴"),
        "{}",
        notice_text(&app)
    );

    // `r` composes a reply in the same box that typing uses.
    app.on_key(key(KeyCode::Char('r')), &tx).expect("reply");
    assert!(app.subagent_reply);
    app.on_paste("先看 10.0.0.0/8".to_string());
    assert_eq!(app.input.text(), "先看 10.0.0.0/8");
}

#[tokio::test]
async fn a_pasted_json_block_is_added_from_the_mcp_panel() {
    let (tx, mut rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_mcp(&mut app, mcp_hub_with_project_server());
    app.handle_command("/mcp", &tx);
    app.on_key(key(KeyCode::Char('a')), &tx).expect("a");

    // The block is pasted as-is: formatted JSON plus the `"名字": {` prefix a
    // copied `mcpServers` entry usually carries. The server points at a closed
    // local port, so the add finishes without touching the network.
    app.on_paste(
        "\"local\": {\n  \"type\": \"http\",\n  \"url\": \"http://127.0.0.1:1/mcp\"\n},\n"
            .to_string(),
    );
    app.on_key(key(KeyCode::Enter), &tx).expect("save");
    assert!(app.pending_input.is_none());

    let message = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("the add must report back")
        .expect("a message");
    let message = match message {
        AppMsg::Mcp(McpEvent::Message(message)) => message,
        _ => panic!("the add must report an MCP message"),
    };
    assert!(message.contains("local"), "{message}");
}

#[tokio::test]
async fn the_empty_skill_panel_offers_install() {
    let (tx, mut rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/skill", &tx);
    assert!(app.skill_panel.is_some(), "an empty /skill must still open");
    let rows = app.skill_panel_rows();
    assert!(
        rows.contains(&skills_mcp::SkillPanelRow::Install),
        "{rows:?}"
    );
    assert!(
        rows.contains(&skills_mcp::SkillPanelRow::Rescan),
        "{rows:?}"
    );
    let text = draw_text_with_width(&mut app, 100);
    assert!(text.contains("安装技能"), "{text}");

    // Enter on the install row asks for a source, then reports a bad path.
    let install = rows
        .iter()
        .position(|row| *row == skills_mcp::SkillPanelRow::Install)
        .expect("install row");
    for _ in 0..install {
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
            .expect("down");
    }
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app.pending_input.is_some(), "the panel asks for the source");
    app.input.insert_str("/nonexistent/duckweed-test-skill");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("install");
    assert!(app.pending_input.is_none());
    // The install runs in the background; the failure comes back as a message.
    let message = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("the install answers")
        .expect("a message");
    app.on_message(message);
    let text: String = app
        .messages
        .iter()
        .map(|entry| entry.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("安装技能失败"), "{text}");
}

#[test]
fn the_empty_mcp_panel_offers_add() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/mcp", &tx);
    assert!(app.mcp_panel.is_some(), "an empty /mcp must still open");
    let rows = app.mcp_panel_rows();
    assert!(rows.contains(&skills_mcp::McpPanelRow::Add), "{rows:?}");
    let text = draw_text_with_width(&mut app, 100);
    assert!(text.contains("添加服务器"), "{text}");

    // `a` asks for a one-line server spec; an unparsable one is reported.
    app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx)
        .expect("add");
    assert!(app.pending_input.is_some());
    app.input.insert_str("only-a-name");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("save");
    assert!(app.pending_input.is_none());
    let text: String = app
        .messages
        .iter()
        .map(|entry| entry.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("添加 MCP 服务器失败"), "{text}");
}

#[test]
fn panels_with_actions_mouse_select_the_action_rows() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/skill", &tx);
    let len = app.skill_panel_rows().len();
    app.mouse_select(MouseListKind::Skills, len - 1, &tx);
    assert_eq!(app.skill_panel, Some(len - 1));
}

#[test]
fn every_action_panel_has_rows_in_a_fresh_session() {
    for kind in [
        settings::PanelKind::Search,
        settings::PanelKind::Plugins,
        settings::PanelKind::Hooks,
        settings::PanelKind::Tasks,
        settings::PanelKind::Memory,
    ] {
        let mut app = tool_test_app();
        app.open_action_panel(kind);
        let rows = app.action_panel_rows();
        assert!(!rows.is_empty(), "{kind:?} has no rows");
        for (label, _) in &rows {
            assert!(!label.trim().is_empty(), "{kind:?} has an empty label");
        }
    }
}

/// Enter on a memory row used to push the note's lines into the transcript,
/// where the open panel covered them. The note now becomes the panel content.
#[test]
fn opening_a_memory_shows_the_note_in_a_detail_panel() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/memory", &tx);
    assert_eq!(
        app.action_panel.map(|panel| panel.kind),
        Some(settings::PanelKind::Memory)
    );

    let entry = MemoryEntry {
        scope: MemoryScope::Project,
        title: "回连要点".to_string(),
        tags: vec!["网络".to_string()],
        text: "回连要点
监听 :0，回连地址多候选
验证：goscanner -tar 打包后看 scan_error.log"
            .to_string(),
        updated: 0,
    };
    // Reading a note cancels a half-armed delete confirmation.
    app.panel_confirm = Some("回连要点".to_string());
    app.show_memory_entry(&entry);
    assert!(app.panel_confirm.is_none());
    assert!(app.panel_detail.is_some());

    let text = draw_text(&mut app);
    for needle in [
        "回连要点",
        "回连地址多候选",
        "验证：goscanner-tar打包后看scan_error.log",
    ] {
        assert!(
            text.contains(needle),
            "the note is not readable in the panel: {text}"
        );
    }
    assert!(text.contains("作用域：项目"), "{text}");
    assert!(text.contains("Esc返回"), "{text}");
    assert!(
        app.messages.is_empty(),
        "the note must not be printed behind the panel"
    );

    // The detail is the list's second level: same left edge and width as the
    // list, not a centered modal.
    let rows = draw_rows(&mut app, 100, 28);
    let border = rows
        .iter()
        .find(|row| row.starts_with('┌') && row.contains('记'))
        .expect("detail border row");
    assert!(
        border.starts_with('┌'),
        "the detail must be left-aligned like the list: {border}"
    );
    assert!(
        border.contains("────────────────"),
        "the detail must keep the list's box: {border}"
    );

    // The list's own keys must not fire behind the detail.
    for code in [
        KeyCode::Char('d'),
        KeyCode::Char('u'),
        KeyCode::Char('a'),
        KeyCode::Char('i'),
        KeyCode::Char('r'),
        KeyCode::Enter,
    ] {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE), &tx)
            .expect("inert key");
        assert!(app.panel_detail.is_some(), "{code:?} closed the detail");
        assert!(app.messages.is_empty(), "{code:?} ran a list action");
    }

    // Esc closes the detail and lands back on the list, not in the chat.
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.panel_detail.is_none());
    assert!(
        app.action_panel.is_some(),
        "Esc in the detail must return to the list"
    );
}

#[test]
fn a_long_memory_scrolls_inside_its_detail_panel() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/memory", &tx);
    let mut text = String::from(
        "长记忆
",
    );
    for index in 1..=60 {
        text.push_str(&format!("第{index}行内容\n"));
    }
    let entry = MemoryEntry {
        scope: MemoryScope::User,
        title: "长记忆".to_string(),
        tags: Vec::new(),
        text,
        updated: 0,
    };
    app.show_memory_entry(&entry);
    let top = draw_text(&mut app);
    assert!(top.contains("第1行内容"), "{top}");

    // End jumps to the last page; the offset is clamped to the content.
    app.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &tx)
        .expect("end");
    let tail = draw_text(&mut app);
    assert!(
        tail.contains("第60行内容"),
        "End must reach the tail: {tail}"
    );
    assert!(
        !tail.contains("第1行内容"),
        "the first line must scroll away: {tail}"
    );
    let last_page = app.panel_detail.as_ref().expect("detail").scroll;
    assert!(last_page > 0);

    // PageUp, then Home, walk back without leaving the content window.
    app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), &tx)
        .expect("page up");
    assert!(app.panel_detail.as_ref().expect("detail").scroll < last_page);
    app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), &tx)
        .expect("home");
    assert_eq!(app.panel_detail.as_ref().expect("detail").scroll, 0);
}

#[test]
fn a_panel_test_search_opens_its_result_in_a_detail_panel() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    assert_eq!(
        app.action_panel.map(|panel| panel.kind),
        Some(settings::PanelKind::Search)
    );

    app.on_message(AppMsg::SearchTest("搜索结果一\n搜索结果二".to_string()));
    assert!(
        app.panel_detail.is_some(),
        "the result must open in the panel"
    );
    let text = draw_text(&mut app);
    assert!(text.contains("网页搜索结果"), "{text}");
    assert!(text.contains("搜索结果二"), "{text}");
    // The transcript keeps the record for after the panel closes.
    assert_eq!(app.messages.len(), 1);
    assert!(app.messages[0].content.contains("搜索结果二"));
}

/// A panel result arrives while a value is being typed for that same panel:
/// the input prompt must keep priority, and the result still has to be seen.
#[test]
fn a_pending_input_wins_over_an_async_search_result() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    app.handle_command("/search", &tx);
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
        .expect("down");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app.pending_input.is_some(), "the panel asks for the key");

    app.on_message(AppMsg::SearchTest("迟到的一行结果".to_string()));
    assert!(
        app.panel_detail.is_none(),
        "the key prompt must not be replaced by the result"
    );
    assert!(
        app.notice
            .as_ref()
            .is_some_and(|notice| notice.text.contains("迟到的一行结果")),
        "the result must still be visible: {:?}",
        app.notice.as_ref().map(|notice| &notice.text)
    );
    assert!(app.messages[0].content.contains("迟到的一行结果"));
}

/// Every operation started from a panel answers through `on_message`; the
/// status bar is the one place a panel never covers, so each answer must be
/// mirrored there while the transcript keeps the record.
#[test]
fn panel_action_results_stay_visible_in_the_notice() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    let notice = |app: &App| {
        app.notice
            .as_ref()
            .map(|notice| notice.text.clone())
            .unwrap_or_default()
    };

    // /tasks: Enter stops or closes a task.
    app.handle_command("/tasks", &tx);
    app.on_message(AppMsg::Panel("已终止后台任务 t1".to_string()));
    assert!(
        notice(&app).contains("已终止后台任务 t1"),
        "the tasks panel hid its result: {}",
        notice(&app)
    );
    app.action_panel = None;
    app.notice = None;

    // /plugin: Enter/u/i answer with an extension reload message.
    app.open_action_panel(settings::PanelKind::Plugins);
    app.on_message(AppMsg::Extensions(Ok("已启用插件 demo".to_string())));
    assert!(
        notice(&app).contains("已启用插件 demo"),
        "the plugin panel hid its result: {}",
        notice(&app)
    );
    app.action_panel = None;
    app.notice = None;

    // /skill: i reports the install outcome.
    app.handle_command("/skill", &tx);
    app.on_message(AppMsg::SkillInstalled(Err("下载失败".to_string())));
    assert!(
        notice(&app).contains("安装技能失败"),
        "the skill panel hid its result: {}",
        notice(&app)
    );
    app.skill_panel = None;
    app.notice = None;

    // /mcp: management actions answer with hub events.
    app.handle_command("/mcp", &tx);
    app.on_message(AppMsg::Mcp(McpEvent::Message(
        "已重连全部 MCP 服务器".to_string(),
    )));
    assert!(
        notice(&app).contains("已重连全部 MCP 服务器"),
        "the MCP panel hid its result: {}",
        notice(&app)
    );

    // The transcript still holds the records for after the panel closes.
    let text: String = app
        .messages
        .iter()
        .map(|entry| entry.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for expected in ["已终止后台任务 t1", "已重连全部 MCP 服务器"] {
        assert!(text.contains(expected), "{expected} missing from: {text}");
    }
}

/// Background receipts (compaction, automatic memory) are not panel actions,
/// but they land in the same covered transcript rows. All overlay states that
/// hide the transcript must mirror them; without an overlay they stay quiet.
#[test]
fn transcript_lines_are_mirrored_while_an_overlay_is_open() {
    let mut app = tool_test_app();
    let notice = |app: &App| {
        app.notice
            .as_ref()
            .map(|notice| notice.text.clone())
            .unwrap_or_default()
    };
    let message = "后台完成：已自动记住 2 条";

    // Command palette (input starts a slash command).
    app.input.set_text("/");
    app.push_system(message.to_string());
    assert!(notice(&app).contains(message), "palette");
    app.input.clear();
    app.notice = None;

    for label in ["cost", "think", "resume", "queued", "plan"] {
        match label {
            "cost" => app.cost_open = true,
            "think" => app.think_index = Some(0),
            "resume" => app.resume_index = Some(0),
            "queued" => app.queued.push("排队消息".to_string()),
            "plan" => app.plan_offer = Some(PlanOffer { index: 0 }),
            _ => unreachable!(),
        }
        app.push_system(message.to_string());
        assert!(notice(&app).contains(message), "{label} hid the line");
        app.cost_open = false;
        app.think_index = None;
        app.resume_index = None;
        app.queued.clear();
        app.plan_offer = None;
        app.notice = None;
    }

    // No overlay: the line goes to the transcript only.
    app.push_system("普通系统行".to_string());
    assert!(app.notice.is_none(), "a visible transcript needs no notice");
}

/// The plan body lives in the transcript above the approval panel; paging must
/// let the user read it before approving.
#[test]
fn the_plan_offer_can_scroll_the_plan_above_it() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    for index in 1..=25 {
        app.messages.push(ChatEntry::new(
            RoleKind::Assistant,
            format!("计划第{index}段"),
        ));
    }
    app.plan_offer = Some(PlanOffer { index: 0 });
    let _ = draw_text(&mut app);
    assert!(app.auto_scroll);
    assert!(app.scroll_max > 0, "the transcript must be scrollable");

    app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), &tx)
        .expect("page up");
    assert!(!app.auto_scroll, "paging must stop following the tail");
    assert!(app.scroll < app.scroll_max);
}

/// The subagent view is full-screen and has no chat status bar, so a transient
/// notice would be invisible without its own status row.
#[test]
fn the_subagent_view_shows_transient_notices() {
    let mut app = tool_test_app();
    let (started, _child_rx) = started_msg("1-1", "recon");
    feed(&mut app, started);
    app.subagent_view = Some(0);
    app.flash("已中断子代理 recon".to_string());
    let text = draw_text(&mut app);
    assert!(text.contains("已中断子代理recon"), "{text}");
}

#[test]
fn search_command_configures_provider_and_keys() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();

    app.handle_command("/search provider brave", &tx);
    assert_eq!(
        app.services().search.get().provider.as_deref(),
        Some("brave"),
        "the provider is stored in the session settings"
    );

    app.handle_command("/search provider fofa", &tx);
    assert_eq!(
        app.services().search.get().provider.as_deref(),
        Some("fofa"),
        "FOFA is a selectable provider"
    );

    app.handle_command("/search key deepseek sk-deepseek-secret-1234", &tx);
    assert_eq!(
        app.services().search.get().deepseek_api_key.as_deref(),
        Some("sk-deepseek-secret-1234")
    );
    let notice = app
        .notice
        .as_ref()
        .map(|notice| notice.text.clone())
        .unwrap_or_default();
    assert!(notice.contains("sk-d…1234"), "status is masked: {notice}");
    assert!(
        !notice.contains("sk-deepseek-secret-1234"),
        "the full key must never reach the transcript: {notice}"
    );

    app.handle_command("/search key remove deepseek", &tx);
    assert!(app.services().search.get().deepseek_api_key.is_none());

    app.handle_command("/search key fofa fofa-secret-5678", &tx);
    assert_eq!(
        app.services().search.get().fofa_api_key.as_deref(),
        Some("fofa-secret-5678")
    );
    let notice = app
        .notice
        .as_ref()
        .map(|notice| notice.text.clone())
        .unwrap_or_default();
    assert!(notice.contains("fofa…5678"), "status is masked: {notice}");
    assert!(
        !notice.contains("fofa-secret-5678"),
        "the full key must never reach the transcript: {notice}"
    );
    app.handle_command("/search key remove fofa", &tx);
    assert!(app.services().search.get().fofa_api_key.is_none());

    app.handle_command("/search base-url https://gateway.example/", &tx);
    assert_eq!(
        app.services().search.get().base_url.as_deref(),
        Some("https://gateway.example")
    );
    app.handle_command("/search base-url reset", &tx);
    assert!(app.services().search.get().base_url.is_none());
}

#[test]
fn search_command_rejects_bad_arguments() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let notice = |app: &App| {
        app.notice
            .as_ref()
            .map(|notice| notice.text.clone())
            .unwrap_or_default()
    };

    app.handle_command("/search provider bing", &tx);
    assert!(app.services().search.get().provider.is_none());
    assert!(notice(&app).contains("未知搜索服务"), "{}", notice(&app));

    app.handle_command("/search key", &tx);
    assert!(
        notice(&app).contains("用法：/search key"),
        "{}",
        notice(&app)
    );
    app.handle_command("/search key brave", &tx);
    assert!(
        app.services().search.get().brave_api_key.is_none(),
        "a missing key must not be stored"
    );

    app.handle_command("/search base-url ftp://x", &tx);
    assert!(app.services().search.get().base_url.is_none());
    assert!(notice(&app).contains("http://"), "{}", notice(&app));

    app.handle_command("/search nope", &tx);
    assert!(
        notice(&app).contains("未知的 /search 子命令"),
        "{}",
        notice(&app)
    );
}

#[tokio::test]
async fn extension_commands_open_panels_or_produce_output() {
    let mut app = App::new(partial_complete()).expect("app");
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);

    // Bare commands open their action panel instead of dumping state lines.
    for (command, kind) in [
        ("/tasks", settings::PanelKind::Tasks),
        ("/hooks", settings::PanelKind::Hooks),
        ("/plugin", settings::PanelKind::Plugins),
        ("/memory", settings::PanelKind::Memory),
        ("/search", settings::PanelKind::Search),
    ] {
        app.handle_command(command, &tx);
        assert_eq!(
            app.action_panel.map(|panel| panel.kind),
            Some(kind),
            "{command} must open its panel"
        );
        let rows = app.action_panel_rows();
        assert!(!rows.is_empty(), "{command} panel is empty");
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
            .expect("esc");
        assert!(app.action_panel.is_none(), "{command} panel must close");
    }

    // Explicit subcommands keep working as text for scripts.
    app.handle_command("/trust status", &tx);
    let text: String = app
        .messages
        .iter()
        .map(|entry| entry.content.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("项目信任"), "{text}");
    assert!(
        duckweed_core::app::commands::help_text(3).contains("/tasks")
            && duckweed_core::app::commands::help_text(3).contains("/trust"),
        "help must list the new commands"
    );
}

#[test]
fn tasks_and_subagent_status_tools_are_advertised() {
    let services = duckweed_core::app::Services::empty();
    let names: Vec<String> = duckweed_core::tools::definitions(&services)
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    for expected in [
        "task_output",
        "shell_open",
        "memory_save",
        "subagent_status",
        "subagent_result",
    ] {
        assert!(names.contains(&expected.to_string()), "missing {expected}");
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn goto_custom_base_url(app: &mut App, tx: &mpsc::Sender<AppMsg>) {
    app.on_key(key(KeyCode::Enter), tx).expect("protocol");
    for _ in 0..companies_for(ApiFormat::OpenAiChat).len() {
        app.on_key(key(KeyCode::Down), tx).expect("down");
    }
    app.on_key(key(KeyCode::Enter), tx).expect("custom");
}

#[test]
fn tagline_fades_from_light_to_dark_red() {
    let spans = red_gradient("AI Red-Team Harness");
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    assert_eq!(text, "AI Red-Team Harness");
    assert_eq!(spans.len(), "AI Red-Team Harness".chars().count());

    let colors: Vec<Option<Color>> = spans.iter().map(|span| span.style.fg).collect();
    assert_eq!(colors.first(), Some(&Some(Color::Indexed(RED_RAMP[0]))));
    assert_eq!(
        colors.last(),
        Some(&Some(Color::Indexed(RED_RAMP[RED_RAMP.len() - 1])))
    );
    // Every character uses a ramp colour and the ramp never brightens.
    let positions: Vec<usize> = colors
        .iter()
        .map(|color| match color {
            Some(Color::Indexed(index)) => RED_RAMP
                .iter()
                .position(|stop| stop == index)
                .unwrap_or_else(|| panic!("{index} is not a ramp colour")),
            other => panic!("tagline must use indexed reds, got {other:?}"),
        })
        .collect();
    for pair in positions.windows(2) {
        assert!(pair[0] <= pair[1], "gradient must not brighten: {pair:?}");
    }

    // The logo line carries the gradient between the grey separators.
    let logo = duckweed_logo(120);
    let tagline = logo
        .iter()
        .find(|line| {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            text.contains("AI Red-Team Harness")
        })
        .expect("tagline line");
    assert!(tagline.spans.iter().any(|span| matches!(
        span.style.fg,
        Some(Color::Indexed(index)) if RED_RAMP.contains(&index)
    )));
}

/// Row of the first logo line whose text contains `needle`.
fn logo_row(logo: &[Line<'static>], needle: &str) -> usize {
    logo.iter()
        .position(|line| {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            text.contains(needle)
        })
        .unwrap_or_else(|| panic!("logo line with {needle:?}"))
}

#[test]
fn logo_splits_the_brand_around_the_waterline() {
    let logo = duckweed_logo(120);
    let water = logo_row(&logo, "~ ~ ~ ~");
    let duckweed = logo_row(&logo, "Duckweed");
    let brand = logo_row(&logo, "浮萍");
    let harness = logo_row(&logo, "AI Red-Team Harness");
    let motto = logo_row(&logo, "风起于青萍之末");
    // The name (Duckweed / 浮萍) sits above the blue waves, in the pocket left
    // of the tail.
    assert!(duckweed < water, "Duckweed must sit above the waves");
    assert!(brand < water, "浮萍 must sit above the waves");
    assert_eq!(duckweed + 1, brand);
    // On a wide terminal the harness line and the motto use the blank space
    // right of the art, as one aligned two-line block.
    assert_eq!(harness + 1, motto);
    for (row, needle) in [(harness, "AI Red-Team Harness"), (motto, "风起于青萍之末")] {
        let text: String = logo[row]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            text.find(needle).unwrap_or(0) >= 36,
            "the harness block must sit right of the art: {text:?}"
        );
    }
    // The redundant "MIT · Rust" suffix is gone from the wordmark.
    let text: String = logo
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains("MIT"), "MIT must be gone: {text}");
    assert!(!text.contains("Rust"), "Rust must be gone: {text}");
}

#[test]
fn narrow_logo_stacks_the_harness_line_under_the_art() {
    let logo = duckweed_logo(60);
    let water = logo_row(&logo, "~ ~ ~ ~");
    let harness = logo_row(&logo, "AI Red-Team Harness");
    assert!(
        harness > water,
        "a narrow terminal keeps the harness line below the art"
    );
}

#[test]
fn welcome_version_tracks_the_workspace_version() {
    // Release bumps only touch Cargo.toml; the release workflow already refuses
    // a tag that differs from that version, so the screen must read the same
    // value instead of a second hand-maintained constant.
    assert_eq!(
        duckweed_version(),
        format!("v{}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn logo_prints_the_version_after_the_name() {
    let version = duckweed_version();
    // Both layouts keep the same art: the version lives in the pocket between
    // the name and the tail, so it must not move the tail on either width.
    for width in [120, 60] {
        let logo = duckweed_logo(width);
        let row = logo_row(&logo, "浮萍");
        let text: String = logo[row]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            text.contains(&format!("浮萍 {version}")),
            "the version must trail the name at width {width}: {text:?}"
        );
        let art_at = text.find(r#"/  '.___.-'"#).expect("tail art");
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(&text[..art_at]),
            18,
            "the tail must stay at its column at width {width}: {text:?}"
        );
    }
}

#[test]
fn logo_stays_at_the_top_of_the_conversation() {
    let mut app = App::new(partial_complete()).expect("app");
    let text = draw_text(&mut app);
    assert!(text.contains("Duckweed"), "logo not rendered: {text}");
    assert!(text.contains("浮萍"));
    // `draw_text` drops whitespace, so the version follows the name directly.
    assert!(
        text.contains(&format!("浮萍v{}", env!("CARGO_PKG_VERSION"))),
        "version missing from the welcome screen: {text}"
    );
    // The harness line and the motto open the logo block; the wordmark in the
    // pocket above the waterline follows.
    let motto = "风起于青萍之末，浪成于微澜之间。";
    assert!(text.contains(motto), "motto missing: {text}");
    // `draw_text` drops whitespace, so match the words without spaces.
    let harness_at = text.find("Red-Team").expect("harness line");
    let motto_at = text.find(motto).expect("motto line");
    assert!(
        harness_at < motto_at,
        "motto must follow the harness line: {text}"
    );
    assert!(
        !text.contains("输入消息开始对话"),
        "the welcome hint was removed: {text}"
    );

    // A new turn is appended below the logo; the logo is not cleared away.
    app.messages
        .push(ChatEntry::new(RoleKind::User, "hi".into()));
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "hello".into()));
    let text = draw_text(&mut app);
    assert!(text.contains("浮萍"), "logo must stay: {text}");
    assert!(text.contains("hi"), "{text}");
    assert!(text.contains("hello"), "{text}");
}

#[test]
fn renders_chat_input_and_messages() {
    let mut app = App::new(partial_complete()).expect("app");
    app.input.insert_str("你好 hello");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "response text".into()));
    let text = draw_text(&mut app);
    assert!(text.contains("你好hello"), "input not rendered: {text}");
    assert!(text.contains("responsetext"), "message not rendered");
    assert!(text.contains("mock-model"), "status not rendered");
}

#[test]
fn setup_starts_at_protocol_picker() {
    let mut app = App::new(partial_empty()).expect("app");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Protocol);
    let text = draw_text(&mut app);
    assert!(text.contains("选择端点"), "setup not rendered: {text}");
    assert!(text.contains("OpenAIChat"));
    assert!(text.contains("Anthropic"));
}

#[test]
fn protocol_then_company_picks_preset() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    app.on_key(key(KeyCode::Enter), &tx).expect("protocol");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Company);
    app.on_key(key(KeyCode::Enter), &tx).expect("company");
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::ApiKey);
    assert_eq!(setup.provider, Some(ApiFormat::OpenAiChat));
    assert_eq!(setup.base_url.text(), "https://api.deepseek.com");
    assert_eq!(setup.preset_index, Some(0));
}

#[test]
fn company_step_lists_providers_and_custom() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    app.on_key(key(KeyCode::Enter), &tx).expect("protocol");
    let text = draw_text(&mut app);
    assert!(text.contains("DeepSeek"));
    assert!(text.contains("智谱"));
    assert!(text.contains("Kimi"));
    assert!(text.contains("自定义BaseURL"));
}

#[test]
fn company_esc_returns_to_protocol() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    app.on_key(key(KeyCode::Enter), &tx).expect("protocol");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Company);
    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Protocol);
}

#[test]
fn first_run_esc_on_the_protocol_page_quits_startup() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Protocol);
    let text = draw_text(&mut app);
    assert!(text.contains("Esc退出"), "the hint must offer Esc: {text}");

    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(
        app.quit,
        "there is no page behind the first-run wizard: Esc quits"
    );
}

#[test]
fn provider_esc_on_the_protocol_page_returns_to_chat() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/provider", &tx);
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Protocol);
    let text = draw_text(&mut app);
    assert!(text.contains("Esc取消"), "the hint must offer Esc: {text}");

    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(
        app.setup.is_none(),
        "Esc must leave the /provider flow and return to the chat"
    );
    assert!(!app.quit);
}

#[tokio::test]
async fn model_esc_while_fetching_returns_to_chat() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/model", &tx);
    assert_eq!(app.setup.as_ref().expect("setup").step, SetupStep::Fetching);

    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(
        app.setup.is_none(),
        "a hanging model fetch must be escapable"
    );
    assert!(!app.quit);
}

#[test]
fn deepseek_available_under_every_protocol() {
    for format in PROTOCOLS {
        let companies = companies_for(format);
        assert!(
            companies
                .iter()
                .any(|index| PRESETS[*index].name.starts_with("DeepSeek")),
            "DeepSeek missing for {format:?}"
        );
    }
}

#[test]
fn anthropic_protocol_lists_anthropic_companies() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    app.on_key(key(KeyCode::Down), &tx).expect("down");
    app.on_key(key(KeyCode::Down), &tx).expect("down");
    app.on_key(key(KeyCode::Enter), &tx).expect("protocol");
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::Company);
    assert_eq!(setup.provider, Some(ApiFormat::Anthropic));
    let text = draw_text(&mut app);
    assert!(text.contains("Anthropic"));
    assert!(text.contains("DeepSeek"));
}

#[test]
fn providers_cover_all_official_protocols() {
    let names_for = |format: ApiFormat| -> Vec<&'static str> {
        companies_for(format)
            .iter()
            .map(|index| PRESETS[*index].name)
            .collect()
    };
    let providers = [
        "DeepSeek",
        "智谱 API",
        "智谱 Coding Plan",
        "OpenCode Zen",
        "OpenCode Go",
        "Kimi",
    ];
    for format in PROTOCOLS {
        let names = names_for(format);
        for provider in providers {
            if format == ApiFormat::OpenAiResponses && provider.starts_with("OpenCode") {
                assert!(
                    names.iter().all(|name| !name.starts_with(provider)),
                    "{provider} must not provide a Responses preset"
                );
                continue;
            }
            assert!(
                names.iter().any(|name| name.starts_with(provider)),
                "{provider} missing for {format:?}"
            );
        }
    }
    assert!(names_for(ApiFormat::OpenAiChat)
        .iter()
        .any(|name| name.starts_with("OpenAI")));
    assert!(names_for(ApiFormat::OpenAiResponses)
        .iter()
        .any(|name| name.starts_with("OpenAI")));
    assert!(names_for(ApiFormat::Anthropic)
        .iter()
        .any(|name| name.starts_with("Anthropic")));
}

#[test]
fn deepseek_and_zhipu_have_multiple_official_endpoints() {
    let deepseek = PRESETS
        .iter()
        .filter(|preset| preset.name.starts_with("DeepSeek"))
        .count();
    assert!(deepseek >= 3);
    let zhipu = PRESETS
        .iter()
        .filter(|preset| preset.name.starts_with("智谱"))
        .count();
    assert!(zhipu >= 4);
    assert!(PRESETS
        .iter()
        .all(|preset| !preset.name.contains("通义") && !preset.name.contains("豆包")));
}

#[test]
fn thinking_label_animates_slowly_and_shows_elapsed() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, String::new()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);

    // One dot per 600 ms: at most three dots, one new dot per interval.
    for (elapsed_ms, dots) in [(0u128, 1usize), (599, 1), (600, 2), (1_200, 3), (1_800, 1)] {
        app.stream_started = Some(Instant::now() - Duration::from_millis(elapsed_ms as u64));
        let label = app.streaming_label();
        assert!(
            label.starts_with(&format!("· 思考中{}", ".".repeat(dots))),
            "{elapsed_ms} ms -> {label}"
        );
    }

    // The elapsed time follows the label.
    app.stream_started = Some(Instant::now() - Duration::from_millis(3_200));
    let label = app.streaming_label();
    assert!(label.contains("3.2 秒"), "{label}");

    let text = draw_text(&mut app);
    assert!(text.contains("思考中"), "{text}");
    assert!(text.contains("3."), "{text}");
}

#[test]
fn mouse_wheel_scrolls_chat() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    for index in 0..40 {
        app.messages
            .push(ChatEntry::new(RoleKind::User, format!("line {index}")));
    }
    let _ = draw_text(&mut app);
    let before = app.scroll;
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert!(!app.auto_scroll);
    assert!(app.scroll < before);
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert_eq!(app.scroll, before.saturating_sub(3) + 3);
    // Scrolling back to the last line resumes following the output.
    assert!(app.auto_scroll);
}

/// Fill the transcript so the test viewport has something to scroll.
fn scrollable_app() -> App {
    let mut app = tool_test_app();
    for index in 0..40 {
        app.messages
            .push(ChatEntry::new(RoleKind::User, format!("line {index}")));
    }
    app
}

#[test]
fn streaming_output_does_not_drag_a_scrolled_up_view_to_the_bottom() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = scrollable_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, String::new()));
    let _ = draw_text(&mut app);
    app.on_key(key(KeyCode::PageUp), &tx).expect("page up");
    assert!(!app.auto_scroll);
    let scrolled = app.scroll;
    assert!(scrolled > 0, "the transcript must actually be scrolled up");

    // Tokens, tool rows and delivered queue entries all append below the
    // viewport; none of them may pull it back to the bottom.
    for round in 0..3 {
        feed(
            &mut app,
            SessionEvent::Delta {
                gen: 0,
                text: format!("新内容 {round} "),
            },
        );
        let id = format!("call_{round}");
        feed(
            &mut app,
            SessionEvent::ToolStarted {
                gen: 0,
                call: ToolCall::new(&id, "bash", "{\"command\":\"ls\"}"),
            },
        );
        feed(
            &mut app,
            SessionEvent::ToolFinished {
                gen: 0,
                id: id.clone(),
                name: "bash".into(),
                output: "exit_code=0".into(),
                elapsed: Duration::from_millis(5),
            },
        );
        feed(
            &mut app,
            SessionEvent::SteerConsumed {
                gen: 0,
                texts: vec![format!("补充 {round}")],
            },
        );
    }

    let _ = draw_text(&mut app);
    assert!(
        !app.auto_scroll,
        "streaming events must not re-enable following"
    );
    assert_eq!(app.scroll, scrolled, "the viewport must stay where it was");
    let line = app.render_chat_status(120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("已上翻"), "the status must state it: {text}");
}

#[test]
fn scrolling_back_to_the_bottom_resumes_following() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = scrollable_app();
    let _ = draw_text(&mut app);
    app.on_key(key(KeyCode::PageUp), &tx).expect("page up");
    assert!(!app.auto_scroll);

    for _ in 0..20 {
        app.on_key(key(KeyCode::PageDown), &tx).expect("page down");
    }
    assert!(app.auto_scroll, "reaching the last line resumes following");
    assert_eq!(app.scroll, app.scroll_max);
    let line = app.render_chat_status(120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains("已上翻"), "{text}");
}

#[test]
fn think_panel_offers_every_level() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/think", &tx);
    let text = draw_text(&mut app);
    for label in ["关闭", "低", "中", "高", "极高", "最高"] {
        assert!(
            text.contains(&format!("思考强度：{label}")),
            "the panel must offer {label}: {text}"
        );
    }
}

#[test]
fn keyboard_selects_the_highest_think_level() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/think", &tx);
    for _ in 0..THINK_LEVELS.len() - 1 {
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
            .expect("down");
    }
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert_eq!(app.thinking, ThinkingLevel::Max);
    assert!(
        app.notice
            .as_ref()
            .is_some_and(|notice| notice.text.contains("最高")),
        "the status line must confirm the new level"
    );
}

#[test]
fn a_thinking_fallback_lands_in_the_transcript() {
    let mut app = App::new(partial_complete()).expect("app");
    feed(
        &mut app,
        SessionEvent::ThinkingFallback {
            gen: 0,
            fallback: harness_llm::ThinkingFallback {
                requested: ThinkingLevel::Max,
                effective: ThinkingLevel::High,
                kind: harness_llm::ThinkingFallbackKind::Level,
            },
        },
    );
    let entry = app.messages.last().expect("notice entry");
    assert!(matches!(entry.role, RoleKind::System));
    assert!(entry.content.contains("最高"), "{}", entry.content);
    assert!(
        app.session.is_empty(),
        "a UI notice must never enter the model's history"
    );
}

#[test]
fn fallback_notice_explains_a_downgrade() {
    let note = duckweed_core::notices::thinking_fallback(harness_llm::ThinkingFallback {
        requested: ThinkingLevel::Max,
        effective: ThinkingLevel::High,
        kind: harness_llm::ThinkingFallbackKind::Level,
    });
    assert!(note.contains("最高"), "{note}");
    assert!(note.contains("高"), "{note}");
    assert!(
        note.contains("/think"),
        "it must say how to change it: {note}"
    );

    let off = duckweed_core::notices::thinking_fallback(harness_llm::ThinkingFallback {
        requested: ThinkingLevel::Max,
        effective: ThinkingLevel::Off,
        kind: harness_llm::ThinkingFallbackKind::Level,
    });
    assert!(off.contains("关闭"), "{off}");

    let protocol = duckweed_core::notices::thinking_fallback(harness_llm::ThinkingFallback {
        requested: ThinkingLevel::High,
        effective: ThinkingLevel::High,
        kind: harness_llm::ThinkingFallbackKind::Protocol,
    });
    assert!(protocol.contains("兼容模式"), "{protocol}");
}

#[test]
fn mouse_click_selects_think_level() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/think", &tx);
    let _ = draw_text(&mut app);
    let hit = app.mouse_list.expect("think hit");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.area.x + 2,
            row: hit.area.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert_eq!(app.thinking, ThinkingLevel::Low);
}

#[test]
fn mouse_click_runs_command_from_palette() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.set_text("/");
    let _ = draw_text(&mut app);
    let hit = app.mouse_list.expect("command hit");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.area.x + 2,
            row: hit.area.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.role == RoleKind::System && entry.content.contains("/provider")));
}

#[test]
fn mouse_click_positions_input_cursor() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.insert_str("hello");
    let _ = draw_text(&mut app);
    let rect = app.mouse_input.expect("input rect");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 3 + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert_eq!(app.input.cursor(), 2);
}

#[test]
fn think_change_keeps_existing_messages() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::User, "hello".into()));
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "world".into()));
    let before = app.messages.len();
    app.apply_thinking(ThinkingLevel::High);
    assert_eq!(
        app.messages.len(),
        before,
        "transient notice, not a message"
    );
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("思考强度")));
    assert!(app.messages.iter().any(|entry| entry.content == "hello"));
    assert!(app.messages.iter().any(|entry| entry.content == "world"));
    app.handle_command("/help", &tx);
}

#[test]
fn clear_starts_a_new_session() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::User, "old".into()));
    let old_id = app.session.session_id().to_string();
    app.handle_command("/clear", &tx);
    assert_ne!(app.session.session_id(), old_id);
    assert!(app.messages.is_empty(), "a new session starts empty");
}

#[test]
fn resume_restores_saved_conversation() {
    let _env = SESSION_ENV_LOCK.lock().expect("session env lock");
    let temp = std::env::temp_dir().join(format!("duckweed-resume-{}", std::process::id()));
    std::env::set_var("DUCKWEED_SESSION_DIR", &temp);
    let cwd = std::env::current_dir().expect("cwd");
    let data = SessionData {
        version: session::VERSION,
        id: "saved-session".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        created_at: 1,
        updated_at: session::now_secs(),
        format: "openai-chat".into(),
        model: "m".into(),
        thinking: "off".into(),
        context_window: None,
        messages: vec![
            StoredMessage {
                role: "user".into(),
                content: "old question".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
            StoredMessage {
                role: "tool".into(),
                content: "🔧 调用工具 bash {\"command\":\"ls\"}".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
            StoredMessage {
                role: "tool".into(),
                content: "↳ bash 完成（0.3 秒）：exit_code=0".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
            StoredMessage {
                role: "assistant".into(),
                content: "old answer".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
        ],
        api_messages: vec![
            StoredMessage {
                role: "user".into(),
                content: "old question".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
            StoredMessage {
                role: "assistant".into(),
                content: "old answer".into(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: None,
                reasoning: Vec::new(),
            },
        ],
        usage: StoredUsage {
            input_tokens: Some(1),
            output_tokens: Some(2),
        },
    };
    session::save(&data).expect("save session");
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/resume", &tx);
    assert_eq!(app.resume_index, Some(0));
    app.on_key(key(KeyCode::Enter), &tx).expect("enter");
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("old question")));
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("old answer")));
    // Tool activity must survive the gzip round trip.
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("🔧 调用工具 bash")));
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.role == RoleKind::Tool));
    assert_eq!(app.session.history().len(), 2);
    std::env::remove_var("DUCKWEED_SESSION_DIR");
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn completing_a_prefix_uses_the_palette_table() {
    // Regression: `/search` was added to the shared command table while the
    // palette completion still indexed a stale 19-entry copy, so Tab on the
    // newest command panicked with an index out of bounds.
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.input.insert_str("/sea");

    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &tx)
        .expect("tab");
    assert_eq!(app.input.text(), "/search");
}

#[test]
fn every_palette_row_maps_into_the_shared_table() {
    let matches = duckweed_core::app::commands::matches("/");
    assert_eq!(
        matches.len(),
        duckweed_core::app::commands::COMMANDS.len(),
        "a bare slash lists every command"
    );
    for index in matches {
        assert!(
            index < duckweed_core::app::commands::COMMANDS.len(),
            "palette index {index} is out of bounds"
        );
    }
}

#[test]
fn cycling_through_the_whole_palette_does_not_panic() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.input.insert_str("/");
    for _ in 0..duckweed_core::app::commands::COMMANDS.len() + 2 {
        app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &tx)
            .expect("down");
    }
    // The palette is a scroll window now: the selection must stay in view.
    let matches = duckweed_core::app::commands::matches("/");
    let selected = duckweed_core::app::commands::COMMANDS[matches[app.command_index]].0;
    let text = draw_text(&mut app);
    assert!(text.contains(selected), "{selected} is off-screen: {text}");
}

/// The palette stays short: four rows at a time, scrolled by the selection.
#[test]
fn palette_shows_a_short_window_and_scrolls() {
    fn command_rows(rows: &[String]) -> Vec<&String> {
        rows.iter().filter(|row| row.contains("│ /")).collect()
    }

    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.set_text("/");
    let rows = draw_rows(&mut app, 100, 40);
    let first_window = command_rows(&rows);
    assert_eq!(first_window.len(), 4, "the palette shows four rows");
    assert!(first_window[0].contains("/help"), "{first_window:?}");
    assert!(
        rows.iter().any(|row| row.contains("1-4/19")),
        "the window position is not shown"
    );

    for _ in 0..5 {
        app.on_key(key(KeyCode::Down), &tx).expect("down");
    }
    let rows = draw_rows(&mut app, 100, 40);
    let scrolled = command_rows(&rows);
    assert_eq!(scrolled.len(), 4, "the window keeps its height");
    assert!(
        !scrolled[0].contains("/help"),
        "the window did not follow the selection: {scrolled:?}"
    );
    let selected = duckweed_core::app::commands::COMMANDS
        [duckweed_core::app::commands::matches("/")[app.command_index]]
        .0;
    assert!(
        scrolled.iter().any(|row| row.contains(selected)),
        "{selected} scrolled out of view: {scrolled:?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("4-7/19")),
        "the window position did not follow the selection"
    );
    // A click is resolved against the first visible row, not the list start.
    assert_eq!(
        app.mouse_list.map(|hit| hit.start),
        Some(3),
        "clicks no longer resolve from the visible window"
    );
}

/// The palette is a table: every hint starts in the shared column and nothing
/// is clipped at a normal terminal width.
#[test]
fn command_names_are_ascii_and_fit_the_column() {
    let column = super::panels::name_column();
    for (name, _) in duckweed_core::app::commands::COMMANDS {
        assert!(name.is_ascii(), "{name} must be ASCII");
        assert!(
            name.len() <= column,
            "{name} is wider than the shared column"
        );
    }
}

#[test]
fn palette_rows_line_up_after_the_name_column() {
    let column = super::panels::name_column();
    for (name, hint) in duckweed_core::app::commands::COMMANDS {
        assert!(!hint.is_empty(), "{name} needs a hint");
        let row = super::panels::row_text(name, hint);
        assert!(row.starts_with(&format!(" {name}")), "{row}");
        // The prefix is ASCII, so byte and display offsets agree.
        assert_eq!(
            row.len() - hint.len(),
            column + 2,
            "the hint of {name} is not in the shared column: {row}"
        );
    }
}

#[test]
fn palette_rows_are_aligned_and_unclipped() {
    let mut app = App::new(partial_complete()).expect("app");
    app.input.set_text("/");
    let column = super::panels::name_column();
    for (position, (name, hint)) in duckweed_core::app::commands::COMMANDS.iter().enumerate() {
        // Only a window of rows is visible, so park the selection on each
        // command before checking its row.
        app.command_index = position;
        let rows = draw_rows(&mut app, 100, 40);
        let needle = format!(" {name} ");
        let row = rows
            .iter()
            .find(|row| row.contains(&needle))
            .unwrap_or_else(|| panic!("{name} is missing from the palette"));
        // The prefix is ASCII: character offset and screen column agree. One
        // buffer cell is one column, so wide characters show up as a character
        // plus a filler cell.
        let name_start = row[..row.find(&needle).expect("needle")].chars().count() + 1;
        let tail: String = row.chars().skip(name_start + column + 1).collect();
        assert_eq!(
            tail.chars().next(),
            hint.chars().next(),
            "the hint of {name} does not start in the shared column: {row}"
        );
        let spaced = |text: &str| text.split_whitespace().collect::<String>();
        assert!(
            spaced(&tail).starts_with(&spaced(hint)),
            "the hint of {name} is misaligned: {row}"
        );
        assert!(
            !tail.contains('…'),
            "the hint of {name} is clipped at the default width: {row}"
        );
    }
}

#[test]
fn compact_is_listed_in_commands_and_help() {
    assert!(duckweed_core::app::commands::COMMANDS
        .iter()
        .any(|(name, _)| *name == "/compact"));
    assert!(
        duckweed_core::app::commands::help_text(3).contains("/compact"),
        "{}",
        duckweed_core::app::commands::help_text(3)
    );
}

#[test]
fn context_tokens_prefers_the_provider_report() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("这是一些内容")]);
    assert_eq!(
        app.context_tokens(),
        compact::messages_tokens(app.session.history())
    );
    app.last_input_tokens = Some(123_456);
    assert_eq!(app.context_tokens(), 123_456);
}

#[test]
fn auto_compaction_triggers_on_size_then_on_idle() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("x")]);
    let threshold = app.session.context_budget().threshold();
    app.last_input_tokens = Some(threshold);
    assert_eq!(app.auto_compact_reason(), Some(CompactReason::ContextSize));

    app.last_input_tokens = None;
    set_history(&mut app, vec![Message::user("a".repeat(4 * 30_000))]);
    app.task_finished_at =
        Some(Instant::now() - compact::IDLE_COMPACT_AFTER - Duration::from_secs(1));
    assert_eq!(app.auto_compact_reason(), Some(CompactReason::Idle));

    app.compacted_this_task = true;
    assert_eq!(app.auto_compact_reason(), None, "idle compaction runs once");
}

#[test]
fn idle_compaction_skips_a_context_that_fits_the_kept_span() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("a".repeat(4 * 10_000))]);
    app.task_finished_at =
        Some(Instant::now() - compact::IDLE_COMPACT_AFTER - Duration::from_secs(1));
    assert_eq!(app.auto_compact_reason(), None);
}

#[test]
fn the_compaction_threshold_follows_the_configured_window() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("x")]);
    app.model_windows.insert("mock-model".into(), 32_000);
    app.session.set_model_windows(app.model_windows.clone());
    let budget = app.session.context_budget();
    assert_eq!(budget.window, 32_000);
    assert!(budget.threshold() < 32_000);
    assert!(
        budget.threshold() < app.session.context_budget().window,
        "a small window must compact below its size"
    );

    // The tick and the /cost panel read the same budget.
    app.last_input_tokens = Some(budget.threshold());
    assert_eq!(app.auto_compact_reason(), Some(CompactReason::ContextSize));
    app.last_input_tokens = Some(budget.threshold() - 1);
    assert_eq!(app.auto_compact_reason(), None);
}

#[test]
fn an_applied_compaction_is_announced() {
    let mut app = tool_test_app();
    app.last_input_tokens = Some(20_000);
    app.on_compaction_applied(CompactionReport {
        task: "实现上下文压缩".into(),
        before_tokens: 20_000,
        after_tokens: 1_200,
        retrying: false,
    });

    assert_eq!(app.last_input_tokens, None);
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("已压缩上下文")));
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("任务：实现上下文压缩")));
}

#[test]
fn a_failed_compaction_is_reported_without_touching_the_history() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("保留我")]);
    app.on_compaction_failed(CompactReason::Manual, "网络错误".into());
    assert_eq!(app.session.history().len(), 1);
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("上下文压缩失败")));
}

#[test]
fn a_failed_overflow_recovery_is_an_error_not_a_backoff_notice() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("保留我")]);
    app.on_compaction_failed(CompactReason::Overflow, "请求被拒绝".into());
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("自动压缩失败")));
    assert!(!app
        .messages
        .iter()
        .any(|entry| entry.content.contains("5 分钟内不再自动重试")));
}

#[tokio::test]
async fn overflow_recovery_compacts_and_retries_once() {
    let mut app = tool_test_app();
    set_history(
        &mut app,
        vec![
            Message::user("原始需求"),
            Message::assistant("已完成一部分"),
        ],
    );

    let event = app.session.accept(SessionEvent::RunOverflow {
        gen: app.session.generation(),
        message: "prompt is too long: 150000 tokens > 131072 maximum".into(),
        window: Some(131_072),
    });
    let Some(SessionEvent::OverflowRecovery { window, .. }) = event else {
        panic!("the runtime must start a recovery compaction");
    };
    app.on_session_event(SessionEvent::OverflowRecovery {
        gen: app.session.generation(),
        message: "prompt is too long".into(),
        window,
    });
    assert!(app.session.is_compacting());
    assert_eq!(app.session.context_window(), Some(131_072));
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("正在压缩后重试")));

    // The runtime applies the summary and starts the retry run.
    let event = app
        .session
        .accept(SessionEvent::Compacted {
            gen: app.session.generation(),
            reason: CompactReason::Overflow,
            split: 0,
            before_tokens: 150_000,
            result: Ok("TASK: 继续任务\n\n摘要".into()),
            window_hint: None,
        })
        .expect("compaction event");
    let SessionEvent::CompactionApplied { report, .. } = event else {
        panic!("the compaction must apply");
    };
    assert!(report.retrying);
    assert_eq!(app.session.history()[0].role, Role::User);
    assert!(app.session.history()[0].content.contains("摘要"));
    assert!(app.session.is_streaming(), "the interrupted turn retries");
    app.session.cancel("测试结束", "已取消");
}

#[test]
fn compact_without_context_only_warns() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session.clear();
    app.handle_command("/compact", &tx);
    assert!(!app.session.is_compacting());
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("没有可压缩的上下文")));
}

#[test]
fn failed_compaction_backs_off_instead_of_retrying_every_tick() {
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("x")]);
    let threshold = app.session.context_budget().threshold();
    app.last_input_tokens = Some(threshold);
    let event = app
        .session
        .accept(SessionEvent::Compacted {
            gen: app.session.generation(),
            reason: CompactReason::ContextSize,
            split: 0,
            before_tokens: threshold,
            result: Err("endpoint down".into()),
            window_hint: None,
        })
        .expect("compaction event");
    app.on_session_event(event);
    assert_eq!(
        app.auto_compact_reason(),
        None,
        "must not retry immediately"
    );
    assert!(!app.compacted_this_task);
}

#[test]
fn compacting_state_is_visible_and_escape_cancels() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Compacting);
    let text = draw_text(&mut app);
    assert!(text.contains("压缩上下文"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(!app.session.is_compacting());
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("已取消压缩上下文")));
}

#[test]
fn cost_panel_shows_session_usage() {
    let mut app = App::new(partial_complete()).expect("app");
    app.stats.entry(app.model.clone()).or_default().requests = 3;
    app.stats.entry(app.model.clone()).or_default().usage = TokenUsage {
        input_tokens: Some(1200),
        output_tokens: Some(3400),
    };
    app.cost_open = true;
    let text = draw_text(&mut app);
    assert!(text.contains("本次会话用量"));
    assert!(text.contains("mock-model"));
    assert!(text.contains("1200"));
    assert!(text.contains("3400"));
    assert!(text.contains("合计"));
}

#[test]
fn think_picker_changes_level_and_status() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/think", &tx);
    assert_eq!(app.think_index, Some(0));
    let text = draw_text(&mut app);
    assert!(text.contains("思考强度"));
    app.on_key(key(KeyCode::Down), &tx).expect("down");
    app.on_key(key(KeyCode::Enter), &tx).expect("enter");
    assert!(app.think_index.is_none());
    assert_eq!(app.thinking, ThinkingLevel::Low);
    // The change is announced as a notice…
    let text = draw_text(&mut app);
    assert!(text.contains("思考强度"), "{text}");
    // …and the right side of the status bar shows model + thinking while
    // the info window is open and no notice is pending.
    app.notice = None;
    let text = draw_text(&mut app);
    assert!(text.contains("思考：低"), "{text}");
}

#[test]
fn provider_command_reopens_provider_setup() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/provider", &tx);
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::Protocol);
    assert!(setup.from_chat);
    assert!(setup.api_key.is_empty());
}

#[tokio::test]
async fn model_esc_cancels_switch_instead_of_going_back() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    let messages_before = app.messages.len();
    app.handle_command("/model", &tx);
    app.on_models(Ok(vec!["model-x".into()]));
    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(app.setup.is_none());
    assert_eq!(app.messages.len(), messages_before);
    assert!(!app.quit);
}

#[test]
fn first_run_model_esc_does_not_go_back_to_key() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_missing_model()).expect("app");
    app.on_models(Ok(vec!["model-x".into()]));
    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::Model);
}

#[test]
fn slash_palette_lists_and_tab_completes() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.insert_char('/');
    let text = draw_text(&mut app);
    assert!(text.contains("命令"));
    assert!(text.contains("/help"));
    assert!(text.contains("/model"));
    app.on_key(key(KeyCode::Down), &tx).expect("down");
    app.on_key(key(KeyCode::Tab), &tx).expect("tab");
    assert_eq!(app.input.text(), "/clear");
}

#[test]
fn slash_palette_filters_and_enter_runs_selected() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.set_text("/m");
    let text = draw_text(&mut app);
    assert!(text.contains("/model"));
    assert!(text.contains("/mcp"));
    assert!(!text.contains("/exit"));
    app.input.set_text("/");
    app.on_key(key(KeyCode::Enter), &tx).expect("enter");
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.role == RoleKind::System && entry.content.contains("/model")));
}

#[test]
fn base_url_placeholder_is_not_input() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    goto_custom_base_url(&mut app, &tx);
    assert!(app.setup.as_ref().expect("setup").base_url.is_empty());
    let text = draw_text(&mut app);
    assert!(text.contains("https://api.openai.com/v1"));
    app.setup
        .as_mut()
        .expect("setup")
        .base_url
        .insert_str("https://example.com");
    let text = draw_text(&mut app);
    assert!(!text.contains("https://api.openai.com/v1"));
    assert!(text.contains("https://example.com"));
}

#[test]
fn models_result_moves_to_model_picker() {
    let mut app = App::new(partial_missing_model()).expect("app");
    app.on_models(Ok(vec!["model-b".into(), "model-a".into()]));
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::Model);
    assert_eq!(
        setup.models,
        vec!["model-a".to_string(), "model-b".to_string()]
    );
    let text = draw_text(&mut app);
    assert!(text.contains("选择模型"));
    assert!(text.contains("model-a"));
    assert!(text.contains("model-b"));
}

#[test]
fn ctrl_h_acts_as_backspace_in_chat() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.insert_str("abc");
    app.on_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("key");
    assert_eq!(app.input.text(), "ab");
}

#[test]
fn ctrl_h_acts_as_backspace_in_setup_input() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_empty()).expect("app");
    goto_custom_base_url(&mut app, &tx);
    app.setup
        .as_mut()
        .expect("setup")
        .base_url
        .insert_str("abc");
    app.on_key(
        KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("key");
    assert_eq!(app.setup.as_ref().expect("setup").base_url.text(), "ab");
}

#[test]
fn slash_help_and_quit() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/help", &tx);
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.role == RoleKind::System && entry.content.contains("/model")));
    assert!(!app.quit);
    app.handle_command("/quit", &tx);
    assert!(app.quit);
}

#[test]
fn assistant_markdown_is_rendered() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages.push(ChatEntry::new(
        RoleKind::Assistant,
        "# 标题\n\n- 第一项\n\n```rust\nfn main() {}\n```".into(),
    ));
    let text = draw_text(&mut app);
    assert!(text.contains("标题"), "{text}");
    assert!(text.contains("-第一项"), "{text}");
    assert!(text.contains("```rust"), "{text}");
    assert!(text.contains("fnmain(){}"), "{text}");
    // Formatting markers must not leak into the transcript.
    assert!(!text.contains("**"), "{text}");
}

#[test]
fn user_messages_are_rendered_as_markdown_too() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::User, "**important**".into()));
    let text = draw_text(&mut app);
    assert!(text.contains("important"), "{text}");
    assert!(!text.contains("**"), "{text}");
}

#[test]
fn system_messages_stay_plain_text() {
    let mut app = App::new(partial_complete()).expect("app");
    app.push_system("**keep the markers**".to_string());
    let text = draw_text(&mut app);
    assert!(text.contains("**keepthemarkers**"), "{text}");
}

fn tool_test_app() -> App {
    App::new(partial_complete()).expect("app")
}

/// Deliver one event of the current run, the way the event loop does.
fn feed(app: &mut App, event: SessionEvent) {
    let event = event.with_generation(app.session.generation());
    if let Some(event) = app.session.accept(event) {
        app.on_session_event(event);
    }
}

/// Seed the protocol history the way a finished run does.
///
/// `commit`/`replace` are engine-internal now, so tests drive the runtime
/// through the same event entry point a run uses.
fn set_history(app: &mut App, history: Vec<Message>) {
    let gen = app.session.generation();
    let _ = app.session.accept(SessionEvent::RunEnded { gen, history });
}

/// Give a test app its own skill registry.
fn set_skills(
    app: &mut App,
    registry: Arc<std::sync::Mutex<duckweed_core::skills::SkillRegistry>>,
) {
    let mut services = duckweed_core::app::Services::empty();
    services.skills = registry;
    app.session.set_services(Arc::new(services));
}

/// Give a test app its own MCP hub.
fn set_mcp(app: &mut App, hub: Arc<duckweed_core::mcp::McpHub>) {
    let mut services = duckweed_core::app::Services::empty();
    services.mcp = hub;
    app.session.set_services(Arc::new(services));
}

/// A hub with one project server that has not been approved yet.
fn mcp_hub_with_project_server() -> Arc<duckweed_core::mcp::McpHub> {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("duckweed-tui-mcp-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project/.duckweed");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("mcp.json"),
        r#"{"mcpServers": {"demo": {"command": "server"}}}"#,
    )
    .expect("write");
    Arc::new(duckweed_core::mcp::McpHub::load_with(
        &root.join("project"),
        &root.join("home"),
        true,
        Vec::new(),
    ))
}

#[test]
fn tokenizes_quoted_arguments() {
    assert_eq!(
        tokenize("/mcp add ha https://x --header \"Authorization: Bearer x\""),
        vec![
            "/mcp".to_string(),
            "add".to_string(),
            "ha".to_string(),
            "https://x".to_string(),
            "--header".to_string(),
            "Authorization: Bearer x".to_string(),
        ]
    );
    assert_eq!(tokenize("  "), Vec::<String>::new());
}

#[test]
fn parses_both_add_forms() {
    let http = parse_mcp_add(
        &tokenize(
            "/mcp add --project ha https://example.com/mcp --header \"Authorization: Bearer x\"",
        )[2..],
    )
    .expect("http");
    assert_eq!(http.0, McpScope::Project);
    assert_eq!(http.1, "ha");
    assert_eq!(http.2["type"], "http");
    assert_eq!(http.2["url"], "https://example.com/mcp");
    assert_eq!(http.2["headers"]["Authorization"], "Bearer x");

    let stdio =
        parse_mcp_add(&tokenize("/mcp add --env K=V fs -- npx -y server")[2..]).expect("stdio");
    assert_eq!(stdio.0, McpScope::User, "user scope is the default");
    assert_eq!(stdio.1, "fs");
    assert_eq!(stdio.2["type"], "stdio");
    assert_eq!(stdio.2["command"], "npx");
    assert_eq!(stdio.2["args"][1], "server");
    assert_eq!(stdio.2["env"]["K"], "V");

    let error = parse_mcp_add(&tokenize("/mcp add onlyname")[2..]).expect_err("must fail");
    assert!(error.contains("缺少 url"), "{error}");
}

#[test]
fn parses_add_json() {
    let parsed = parse_mcp_add_json(
        &tokenize("/mcp add-json --project demo '{\"command\": \"server\"}'")[2..],
    )
    .expect("json");
    assert_eq!(parsed.0, McpScope::Project);
    assert_eq!(parsed.1, "demo");
    assert_eq!(parsed.2["command"], "server");

    assert!(parse_mcp_add_json(&tokenize("/mcp add-json demo not-json")[2..]).is_err());
}

#[test]
fn parses_a_pasted_mcp_add_spec() {
    // A pasted entry keeps its newlines and indentation.
    let pasted =
        "playwright {\n  \"command\": \"npx\",\n  \"args\": [\"@playwright/mcp@latest\"]\n}";
    let (scope, name, entry) = parse_mcp_add_spec(pasted).expect("pasted json");
    assert_eq!(scope, McpScope::User);
    assert_eq!(name, "playwright");
    assert_eq!(entry["command"], "npx");
    assert_eq!(entry["args"][0], "@playwright/mcp@latest");

    // A single-line object with spaces after the colons parses the same way.
    let (_, name, entry) =
        parse_mcp_add_spec("demo {\"url\": \"https://example.com/mcp\"}").expect("one line");
    assert_eq!(name, "demo");
    assert_eq!(entry["url"], "https://example.com/mcp");

    // Copied from an `mcpServers` block: `"名字": { … },` — the colon is not
    // part of the name and the trailing comma is not part of the object.
    let (_, name, entry) =
        parse_mcp_add_spec("\"snippet\": {\"command\": \"server\"},").expect("snippet");
    assert_eq!(name, "snippet");
    assert_eq!(entry["command"], "server");

    // The URL form still goes through the same entry point.
    let (scope, name, entry) =
        parse_mcp_add_spec("--project demo https://example.com/mcp").expect("url");
    assert_eq!(scope, McpScope::Project);
    assert_eq!(name, "demo");
    assert_eq!(entry["url"], "https://example.com/mcp");

    // A broken document is reported instead of stored.
    assert!(parse_mcp_add_spec("demo {\"command\": ").is_err());
}

#[test]
fn mcp_command_lists_servers_and_opens_the_panel() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();

    app.handle_command("/mcp", &tx);
    assert_eq!(
        app.mcp_panel,
        Some(0),
        "an empty hub still opens the panel with the add row"
    );
    assert!(app.messages.is_empty(), "the panel replaces the text dump");
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.mcp_panel.is_none());

    set_mcp(&mut app, mcp_hub_with_project_server());
    app.handle_command("/mcp list", &tx);
    assert!(
        app.messages
            .iter()
            .any(|entry| entry.content.contains("demo") && entry.content.contains("未连接")),
        "list output missing: {:?}",
        app.messages
            .iter()
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
    );

    app.handle_command("/mcp", &tx);
    assert_eq!(app.mcp_panel, Some(0));
    app.on_mcp_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.mcp_panel.is_none());
}

#[test]
fn mcp_panel_removal_asks_twice() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_mcp(&mut app, mcp_hub_with_project_server());
    app.mcp_panel = Some(0);

    app.on_mcp_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx);
    assert_eq!(app.mcp_remove_confirm.as_deref(), Some("demo"));
    assert_eq!(app.services().mcp.views().len(), 1, "first press only asks");

    app.on_mcp_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(app.mcp_remove_confirm.is_none());
    assert_eq!(app.mcp_panel, Some(0), "Esc cancels the confirmation first");
}

#[test]
fn mcp_tools_join_the_client_tool_list() {
    let mut app = tool_test_app();
    let before = app.tool_definitions().len();
    assert_eq!(
        before,
        duckweed_core::tools::definitions(app.services()).len()
    );
    // With no connected server the built-in list is unchanged.
    set_mcp(&mut app, mcp_hub_with_project_server());
    assert_eq!(app.tool_definitions().len(), before);
}

/// An app whose services carry both a skill and a configured MCP server.
fn app_with_skills_and_mcp(
    skills: std::sync::Arc<Mutex<duckweed_core::skills::SkillRegistry>>,
) -> App {
    let mut app = tool_test_app();
    let mut services = duckweed_core::app::Services::empty();
    services.skills = skills;
    services.mcp = mcp_hub_with_project_server();
    app.session.set_services(Arc::new(services));
    app
}

fn startup_summary(connected: usize, tools: usize, failed: usize) -> McpEvent {
    McpEvent::Updated {
        connected,
        tools,
        failed,
    }
}

#[test]
fn the_startup_summary_is_a_transient_notice() {
    let mut app = app_with_skills_and_mcp(skills_with("alpha", "甲技能"));
    app.on_mcp_event(startup_summary(1, 25, 0));
    assert!(
        app.messages.is_empty(),
        "the start of the session must not spawn transcript blocks"
    );
    assert_eq!(
        app.notice.as_ref().map(|notice| notice.text.as_str()),
        Some("MCP：1 个服务器已连接，共 25 个工具 · 技能：1 个已加载（alpha）"),
        "the summary is one transient line"
    );
}

#[test]
fn the_startup_summary_shows_skills_without_mcp_servers() {
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    app.on_mcp_event(startup_summary(0, 0, 0));
    assert!(app.messages.is_empty());
    assert_eq!(
        app.notice.as_ref().map(|notice| notice.text.as_str()),
        Some("技能：1 个已加载（alpha）")
    );
}

#[test]
fn the_startup_summary_keeps_the_mcp_line_when_no_skill_loads() {
    let mut app = tool_test_app();
    set_mcp(&mut app, mcp_hub_with_project_server());
    app.on_mcp_event(startup_summary(1, 25, 1));
    assert!(app.messages.is_empty());
    assert_eq!(
        app.notice.as_ref().map(|notice| notice.text.as_str()),
        Some("MCP：1 个服务器已连接，共 25 个工具；1 个连接失败，用 /mcp 查看原因")
    );
}

#[test]
fn the_startup_summary_ignores_skills_the_model_cannot_load() {
    let mut app = tool_test_app();
    set_skills(
        &mut app,
        skills_with_frontmatter("manual", "手动技能", "disable-model-invocation: true\n"),
    );
    app.on_mcp_event(startup_summary(0, 0, 0));
    assert!(
        app.messages.is_empty(),
        "nothing is advertised, so nothing is reported"
    );
}

fn push_tool_round(app: &mut App) {
    feed(
        app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}"),
        },
    );
    feed(
        app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_1".into(),
            name: "bash".into(),
            output: "exit_code=0\nstdout:\nok".into(),
            elapsed: Duration::from_millis(1_200),
        },
    );
}

#[test]
fn session_data_keeps_tool_activity_but_drops_system_notices() {
    let mut app = tool_test_app();
    app.push_system("系统提示".to_string());
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑个命令".into()));
    push_tool_round(&mut app);
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "完成".into()));
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, String::new()));

    let data = app.session_data().expect("session data");
    let roles: Vec<&str> = data
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect();
    assert_eq!(roles, vec!["user", "tool", "assistant"]);
    let tool = data.messages[1].tool.as_ref().expect("tool details");
    assert_eq!(tool.name, "bash");
    assert_eq!(tool.arguments, "{\"command\":\"ls\"}");
    assert!(tool.output.as_deref().unwrap_or("").contains("exit_code=0"));
    assert_eq!(tool.elapsed_ms, Some(1_200));
    assert!(
        data.messages
            .iter()
            .all(|message| message.content != "系统提示"),
        "system notices must not be persisted"
    );
}

#[test]
fn apply_session_restores_tool_activity() {
    let mut app = tool_test_app();
    let cwd = std::env::current_dir().expect("cwd");
    app.apply_session(SessionData {
        version: session::VERSION,
        id: "s".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        created_at: 1,
        updated_at: 2,
        format: "openai-chat".into(),
        model: "m".into(),
        thinking: "off".into(),
        context_window: None,
        messages: vec![
            stored("user", "跑个命令"),
            stored("tool", "🔧 调用工具 bash {\"command\":\"ls\"}"),
            stored("tool", "↳ bash 完成（1.2 秒）：exit_code=0"),
            stored("assistant", "完成"),
        ],
        api_messages: vec![
            stored("user", "跑个命令"),
            stored("assistant", ""),
            stored("tool", "exit_code=0"),
            stored("assistant", "完成"),
        ],
        usage: StoredUsage::default(),
    });

    let roles: Vec<RoleKind> = app.messages.iter().map(|entry| entry.role).collect();
    assert!(roles.contains(&RoleKind::Tool), "tool lines restored");
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("🔧 调用工具 bash")));
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("↳ bash 完成（1.2 秒）")));
    let text = draw_text(&mut app);
    assert!(text.contains("工具"), "tool label rendered: {text}");
}

fn stored(role: &str, content: &str) -> StoredMessage {
    StoredMessage {
        role: role.into(),
        content: content.into(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool: None,
        reasoning: Vec::new(),
    }
}

#[test]
fn markdown_layout_is_cached_per_width() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages.push(ChatEntry::new(
        RoleKind::Assistant,
        "# Cached\n\nbody".into(),
    ));
    let _ = draw_text_with_width(&mut app, 100);
    assert_eq!(
        app.messages[0].rendered.as_ref().map(|cache| cache.width),
        Some(98)
    );
    let _ = draw_text_with_width(&mut app, 60);
    assert_eq!(
        app.messages[0].rendered.as_ref().map(|cache| cache.width),
        Some(58)
    );
}

#[test]
fn streaming_delta_invalidates_the_markdown_cache() {
    let mut app = App::new(partial_complete()).expect("app");
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, String::new()));
    let _ = draw_text(&mut app);
    assert!(app.messages[0].rendered.is_some());
    feed(
        &mut app,
        SessionEvent::Delta {
            gen: 0,
            text: "**new** text".into(),
        },
    );
    assert!(app.messages[0].rendered.is_none());
    let text = draw_text(&mut app);
    assert!(text.contains("newtext"), "{text}");
}

#[test]
fn streaming_markdown_with_unclosed_fence_still_draws() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "```rust\nfn x(".into()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    let text = draw_text(&mut app);
    assert!(text.contains("```rust"), "{text}");
    assert!(text.contains("fnx("), "{text}");
    assert!(text.contains("思考中"), "{text}");
}

fn push_two_tool_rounds(app: &mut App) {
    feed(
        app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_a", "bash", "{\"command\":\"ls\"}"),
        },
    );
    feed(
        app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_a".into(),
            name: "bash".into(),
            output: "exit_code=0\nstdout:\nfirst".into(),
            elapsed: Duration::from_millis(900),
        },
    );
    feed(
        app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_b", "bash", "{\"command\":\"pwd\"}"),
        },
    );
    feed(
        app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_b".into(),
            name: "bash".into(),
            output: "exit_code=0\nstdout:\n/tmp".into(),
            elapsed: Duration::from_millis(300),
        },
    );
}

#[test]
fn consecutive_tool_calls_fold_into_one_line() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑两个命令".into()));
    push_two_tool_rounds(&mut app);

    let collapsed = draw_text(&mut app);
    assert!(collapsed.contains("2个工具调用"), "{collapsed}");
    assert!(collapsed.contains("bash×2"), "{collapsed}");
    assert!(!collapsed.contains("first"), "{collapsed}");
    assert!(!collapsed.contains("/tmp"), "{collapsed}");

    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    let expanded = draw_text(&mut app);
    assert!(expanded.contains("2个工具调用"), "{expanded}");
    assert!(expanded.contains("first"), "{expanded}");
    assert!(expanded.contains("/tmp"), "{expanded}");
}

#[test]
fn selection_text_uses_display_columns() {
    let lines = vec![
        Line::from("hello world".to_string()),
        Line::from("second".to_string()),
    ];
    let selection = Selection {
        anchor: SelPos { line: 0, column: 6 },
        focus: SelPos { line: 1, column: 2 },
    };
    assert_eq!(selection_text(&lines, selection), "world\nsec");
    // Trailing blanks are dropped and reversed dragging works too.
    let reversed = Selection {
        anchor: selection.focus,
        focus: selection.anchor,
    };
    assert_eq!(selection_text(&lines, reversed), "world\nsec");
}

#[test]
fn highlight_reverses_only_the_selected_cells() {
    let marked = highlight_line(Line::from("hello".to_string()), 1, 3);
    let text: String = marked
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(text, "hello");
    assert!(
        marked
            .spans
            .iter()
            .any(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
        "selected span must be reversed"
    );
}

#[test]
fn dragging_copies_the_selection_and_clears_it() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    // Put known text under the rows the drag covers; the logo above it must
    // not decide whether the copy reports a result.
    app.messages
        .push(ChatEntry::new(RoleKind::User, "复制这一段文字".into()));
    let _ = draw_text(&mut app);
    let area = app.messages_area.expect("message area");

    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: area.x,
        row: area.y + 16,
        modifiers: KeyModifiers::NONE,
    };
    app.on_mouse(down, &tx).expect("down");
    assert!(app.selection.is_some(), "press starts a selection");

    let drag = MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: area.x + area.width.saturating_sub(1),
        row: area.y + 17,
        modifiers: KeyModifiers::NONE,
    };
    app.on_mouse(drag, &tx).expect("drag");
    let selection = app.selection.expect("selection");
    assert!(selection.normalized().0.line <= selection.normalized().1.line);

    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..drag
    };
    app.on_mouse(up, &tx).expect("up");
    assert!(app.selection.is_none(), "selection is consumed by the copy");
    assert!(
        app.notice.as_ref().is_some_and(
            |notice| notice.text.starts_with("已复制") || notice.text.starts_with("复制失败")
        ),
        "copy must report its result in the corner notice"
    );
}

#[test]
fn dragging_over_a_tool_line_does_not_toggle_it() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑个命令".into()));
    push_tool_round(&mut app);
    let _ = draw_text(&mut app);
    let hit = *app.tool_hits.first().expect("tool hit");
    let area = app.messages_area.expect("message area");
    let scroll = app.scroll as usize;
    assert!(hit.start >= scroll);
    let row = area.y + (hit.start - scroll) as u16;

    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), area.x),
        (
            MouseEventKind::Drag(MouseButton::Left),
            area.x + area.width / 2,
        ),
        (
            MouseEventKind::Up(MouseButton::Left),
            area.x + area.width / 2,
        ),
    ] {
        app.on_mouse(
            MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &tx,
        )
        .expect("mouse");
    }
    let tool = app.messages[hit.entry].tool.as_ref().expect("tool");
    assert!(!tool.expanded, "a drag must not toggle the tool call");
}

#[test]
fn scrolling_clears_a_pending_selection() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let _ = draw_text(&mut app);
    let area = app.messages_area.expect("message area");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 1,
            row: area.y + 16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("down");
    assert!(app.selection.is_some());
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: area.x + 1,
            row: area.y + 16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("scroll");
    assert!(app.selection.is_none());
}

#[test]
fn base64_encodes_for_osc52() {
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    assert_eq!(base64_encode(b"hello!"), "aGVsbG8h");
    assert_eq!(base64_encode("你好".as_bytes()), "5L2g5aW9");
}

#[test]
fn last_assistant_text_skips_empty_and_system_entries() {
    let mut app = tool_test_app();
    assert!(app.last_assistant_text().is_none());
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "第一个回答".into()));
    app.messages
        .push(ChatEntry::new(RoleKind::System, "系统提示".into()));
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "   ".into()));
    assert_eq!(app.last_assistant_text(), Some("第一个回答"));
}

#[test]
fn copy_command_without_an_answer_only_warns() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.handle_command("/copy", &tx);
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("没有可复制的回答")));
}

#[test]
fn copy_command_reports_where_the_text_went() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "要复制的回答".into()));
    app.handle_command("/copy", &tx);
    let notice = &app.notice.as_ref().expect("notice").text;
    assert!(
        notice.contains("已复制") || notice.contains("OSC 52") || notice.contains("复制失败"),
        "unexpected copy notice: {notice}"
    );
}

#[test]
fn ctrl_shift_c_copies_the_last_answer() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "回答内容".into()));
    app.on_key(
        KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    )
    .expect("ctrl-shift-c");
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("复制") || notice.text.contains("OSC 52")));
}

#[test]
fn built_in_prompt_is_used_when_no_override_is_given() {
    let app = tool_test_app();
    let system = app.effective_system();
    assert!(system.contains("Duckweed（浮萍）的作业助手"), "{system}");
    assert!(system.contains("## 作业边界"), "{system}");
    assert!(system.contains("上级目录"), "{system}");
    let workspace = app.workspace_root.to_string_lossy().into_owned();
    assert!(system.contains(&workspace), "workspace missing: {system}");
}

#[test]
fn system_override_replaces_the_built_in_prompt() {
    let mut app = tool_test_app();
    app.system_override = Some("自定义系统提示词".into());
    assert_eq!(app.effective_system(), "自定义系统提示词");
}

#[test]
fn switching_mode_rewrites_the_prompt_and_the_client() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session.set_client(
        LlmClient::with_policy(
            ClientConfig {
                api_format: ApiFormat::OpenAiChat,
                base_url: "https://example.com/v1".into(),
                api_key: "k".into(),
                model: "m".into(),
                system: Some(app.effective_system()),
                max_tokens: None,
                thinking: ThinkingLevel::Off,
                tools: Vec::new(),
            },
            harness_llm::RequestPolicy::defaults(),
        )
        .expect("client"),
    );
    assert!(app
        .session
        .client()
        .and_then(|client| client.config().system.clone())
        .is_some_and(|system| system.contains("auto（自动）模式")));

    app.handle_command("/mode plan", &tx);
    assert_eq!(app.mode(), PermissionMode::Plan);
    let system = app
        .session
        .client()
        .and_then(|client| client.config().system.clone())
        .expect("system");
    assert!(system.contains("plan（只读）模式"), "{system}");
    assert!(!system.contains("auto（自动）模式"), "{system}");
}

#[test]
fn shift_tab_cycles_permission_modes_and_status_shows_them() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    assert_eq!(app.mode(), PermissionMode::Auto);

    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &tx)
        .expect("shift-tab");
    assert_eq!(app.mode(), PermissionMode::AcceptEdits);
    app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &tx)
        .expect("shift-tab");
    assert_eq!(app.mode(), PermissionMode::Plan);
    let text = draw_text(&mut app);
    assert!(text.contains("模式：计划"), "{text}");
    assert!(text.contains("权限模式"), "flash must explain: {text}");
}

#[test]
fn mode_command_switches_and_validates() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.handle_command("/mode manual", &tx);
    assert_eq!(app.mode(), PermissionMode::Manual);
    app.handle_command("/mode nope", &tx);
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("未知权限模式")));
    app.handle_command("/mode", &tx);
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("权限模式")));
}

#[test]
fn approval_requests_from_children_queue_instead_of_overwriting() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let (main_reply, mut main_rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}"),
            reason: "手动模式".into(),
            agent: None,
            reply: main_reply,
        },
    );
    let (child_reply, mut child_rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new("call_2", "read", "{\"path\":\"a\"}"),
            reason: "手动模式".into(),
            agent: Some("recon".into()),
            reply: child_reply,
        },
    );

    assert_eq!(app.approval_queue.len(), 1, "second request must queue");
    assert!(app
        .pending_approval
        .as_ref()
        .is_some_and(|pending| pending.agent.is_none()));
    let text = draw_text(&mut app);
    assert!(text.contains("主Agent"), "{text}");

    // Answering the main request reveals the child's request.
    app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx)
        .expect("allow");
    assert_eq!(
        main_rx.try_recv().expect("decision"),
        PermissionChoice::AllowOnce
    );
    assert!(app.approval_queue.is_empty());
    assert_eq!(
        app.pending_approval
            .as_ref()
            .and_then(|pending| pending.agent.clone()),
        Some("recon".to_string())
    );
    let text = draw_text(&mut app);
    assert!(text.contains("子代理recon"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("deny");
    assert_eq!(
        child_rx.try_recv().expect("decision"),
        PermissionChoice::Deny
    );
    assert!(app.pending_approval.is_none());
}

/// One approval request with the reply channel the panel answers through.
fn approval_event(
    id: &str,
    name: &str,
    arguments: &str,
) -> (SessionEvent, oneshot::Receiver<PermissionChoice>) {
    let (reply, decision) = oneshot::channel();
    (
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new(id, name, arguments),
            reason: "手动模式：每次工具调用都需要确认".into(),
            agent: None,
            reply,
        },
        decision,
    )
}

#[test]
fn a_pending_approval_marks_the_terminal_waiting() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    assert_eq!(app.session_status(), status::SessionStatus::Idle);

    let (event, mut decision) = approval_event("call_1", "bash", "{\"command\":\"ls\"}");
    feed(&mut app, event);
    assert_eq!(app.session_status(), status::SessionStatus::Waiting);

    app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx)
        .expect("allow");
    assert_eq!(
        decision.try_recv().expect("decision"),
        PermissionChoice::AllowOnce
    );
    assert_eq!(app.session_status(), status::SessionStatus::Idle);
}

#[test]
fn queued_approvals_keep_the_terminal_waiting_until_all_are_answered() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    for id in ["call_1", "call_2"] {
        let (event, _decision) = approval_event(id, "bash", "{\"command\":\"ls\"}");
        feed(&mut app, event);
    }
    assert_eq!(app.session_status(), status::SessionStatus::Waiting);

    app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx)
        .expect("allow");
    assert_eq!(app.session_status(), status::SessionStatus::Waiting);

    app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE), &tx)
        .expect("deny");
    assert_eq!(app.session_status(), status::SessionStatus::Idle);
}

#[test]
fn plan_offers_and_trust_prompts_are_waiting_too() {
    let mut app = tool_test_app();
    app.plan_offer = Some(PlanOffer { index: 0 });
    assert_eq!(app.session_status(), status::SessionStatus::Waiting);
    app.plan_offer = None;
    app.trust_prompt = Some(TrustPrompt { index: 0 });
    assert_eq!(app.session_status(), status::SessionStatus::Waiting);
    app.trust_prompt = None;
    assert_eq!(app.session_status(), status::SessionStatus::Idle);
}

#[test]
fn a_running_tool_marks_the_terminal_busy() {
    let mut app = tool_test_app();
    let call = ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}");
    feed(&mut app, SessionEvent::ToolStarted { gen: 0, call });
    assert_eq!(app.session_status(), status::SessionStatus::Busy);

    feed(
        &mut app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_1".into(),
            name: "bash".into(),
            output: "ok".into(),
            elapsed: Duration::from_millis(4),
        },
    );
    assert_eq!(app.session_status(), status::SessionStatus::Idle);
}

fn started_msg(
    id: &str,
    name: &str,
) -> (
    SessionEvent,
    mpsc::UnboundedReceiver<duckweed_core::subagent::ChildCommand>,
) {
    let (commands, rx) = mpsc::unbounded_channel();
    (
        SessionEvent::SubagentStarted {
            gen: 0,
            id: id.into(),
            name: name.into(),
            goal: format!("{name} 的目标"),
            index: 1,
            total: 1,
            commands,
        },
        rx,
    )
}

#[test]
fn finishing_a_run_keeps_children_for_review_but_drops_channels() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    let (msg, _child_rx) = started_msg("1-1", "recon");
    feed(&mut app, msg);
    let (reply, _reply_rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new("c1", "bash", "{\"command\":\"ls\"}"),
            reason: "手动模式".into(),
            agent: Some("recon".into()),
            reply,
        },
    );
    assert_eq!(app.subagents.len(), 1);
    assert!(app.pending_approval.is_some());

    feed(&mut app, SessionEvent::History { gen: 0 });
    assert!(app.pending_approval.is_none());
    assert!(app.approval_queue.is_empty());
    // The child stays visible for review, but is no longer addressable.
    assert_eq!(app.subagents.len(), 1);
    assert!(app.subagents[0].commands.is_none());
    assert_eq!(app.running_subagents(), 0);
    let _ = tx;
}

#[test]
fn subagent_lifecycle_shows_in_the_status_bar() {
    let mut app = tool_test_app();
    let (first, _rx1) = started_msg("1-1", "recon");
    feed(&mut app, first);
    let (second, _rx2) = started_msg("1-2", "deps");
    feed(&mut app, second);
    assert_eq!(app.running_subagents(), 2);
    let text = draw_text(&mut app);
    assert!(text.contains("子代理2/3"), "{text}");
    assert!(text.contains("recon"), "{text}");

    feed(
        &mut app,
        SessionEvent::SubagentFinished {
            gen: 0,
            id: "1-1".into(),
            name: "recon".into(),
            status: "完成".into(),
            elapsed: Duration::from_millis(1_200),
        },
    );
    assert_eq!(app.running_subagents(), 1);
    assert_eq!(app.subagents[0].status, "完成");
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("recon")));
}

/// Build a registry with one skill in a temp workspace.
fn skills_with(
    name: &str,
    description: &str,
) -> std::sync::Arc<std::sync::Mutex<duckweed_core::skills::SkillRegistry>> {
    skills_with_frontmatter(name, description, "")
}

/// Build a registry with one skill whose frontmatter carries `extra` lines.
fn skills_with_frontmatter(
    name: &str,
    description: &str,
    extra: &str,
) -> std::sync::Arc<std::sync::Mutex<duckweed_core::skills::SkillRegistry>> {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "duckweed-tui-skill-{}-{name}-{seq}",
        std::process::id()
    ));
    // Tests share a pid and may reuse a recycled one; start from a clean
    // directory so no earlier run's enable/disable state leaks in.
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("project/.duckweed/skills").join(name);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n{extra}---\n\n# 步骤"),
    )
    .expect("write");
    let registry = duckweed_core::skills::SkillRegistry::load_with_trust(
        &root.join("project"),
        &root.join("state.json"),
        &root.join("home"),
        true,
    );
    std::sync::Arc::new(std::sync::Mutex::new(registry))
}

#[test]
fn skill_show_and_uninstall_commands_work() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    let dir = app
        .services()
        .skills
        .lock()
        .expect("lock")
        .get("alpha")
        .expect("alpha")
        .dir
        .clone();

    app.handle_command("/skill show alpha", &tx);
    let text: String = app
        .messages
        .iter()
        .map(|entry| entry.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("技能：alpha"), "{text}");
    assert!(text.contains("本次加载"), "{text}");

    app.handle_command("/skill uninstall alpha", &tx);
    assert!(!dir.exists(), "uninstall must delete the directory");
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("已卸载技能 alpha")));
}

#[test]
fn panel_uninstall_asks_for_confirmation_first() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    app.skill_panel = Some(0);

    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx)
        .expect("first u");
    assert_eq!(app.skill_uninstall_confirm.as_deref(), Some("alpha"));
    assert!(app
        .services()
        .skills
        .lock()
        .expect("lock")
        .get("alpha")
        .is_some());

    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx)
        .expect("second u");
    assert!(app.skill_uninstall_confirm.is_none());
    assert!(app
        .services()
        .skills
        .lock()
        .expect("lock")
        .get("alpha")
        .is_none());
    assert!(app.skill_panel.is_none(), "empty list closes the panel");
}

#[tokio::test]
async fn a_skill_can_be_invoked_as_a_slash_command() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    app.handle_command("/alpha", &tx);
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("已加载技能：alpha")));
    assert_eq!(
        app.services()
            .skills
            .lock()
            .expect("lock")
            .get("alpha")
            .expect("alpha")
            .usage,
        1
    );
}

#[test]
fn clip_line_never_exceeds_the_budget() {
    use ratatui::text::Line;
    let line = Line::from("这是一个很长的中文标题用于测试裁剪行为");
    let clipped = clip_line(line, 10);
    assert!(clipped.width() <= 10, "{}", clipped.width());
    assert!(clipped
        .spans
        .last()
        .is_some_and(|span| span.content.contains('…')));

    // Wide characters must not be split across the boundary.
    let line = Line::from(vec![
        ratatui::text::Span::styled("ab", Style::default().fg(Color::Red)),
        ratatui::text::Span::raw("你好世界"),
    ]);
    let clipped = clip_line(line, 5);
    assert!(clipped.width() <= 5, "{}", clipped.width());

    // Short lines are untouched.
    let short = Line::from("ok");
    assert_eq!(clip_line(short, 10).width(), 2);
}

#[test]
fn clip_title_fits_inside_the_borders() {
    let title = "技能（Enter 启用/禁用 · u 卸载 · r 重新扫描 · Esc 关闭）（↑/↓ 选择，Enter 确认）";
    let clipped = clip_title(title, 40);
    assert!(clipped.width() <= 38, "{}", clipped.width());
    assert!(clipped.ends_with('…'), "{clipped}");
    assert_eq!(clip_title("短标题", 40), "短标题");
}

#[test]
fn skill_panel_rows_stay_inside_the_box() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    // Transcript text behind the panel: if the panel does not clear its
    // whole row band, these words show up beside the box.
    app.messages.push(ChatEntry::new(
        RoleKind::Assistant,
        "这是一段会垫在技能面板下面的正文内容".repeat(4),
    ));
    set_skills(
        &mut app,
        skills_with(
            "gobyexp-bench",
            "使用用户创建的 GobyEXP-Bench Agent Key 领取限时任务、提交答案并跟踪状态",
        ),
    );
    app.handle_command("/skill", &tx);
    assert!(app.skill_panel.is_some());

    // Wide enough that the panel (84 cols max) leaves space beside it: the
    // transcript must not show through on the panel's rows.
    let backend = TestBackend::new(120, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| app.draw(frame)).expect("draw");
    let buffer = terminal.backend().buffer();
    let area = app.mouse_list.expect("panel area").area;
    assert!(area.x + area.width <= 120, "panel wider than the terminal");
    for row in area.y..area.y + area.height {
        // Nothing from the transcript may peek out beside the panel.
        for col in 0..120u16 {
            if col < area.x || col >= area.x + area.width {
                let cell = buffer
                    .cell((col, row))
                    .map(|cell| cell.symbol())
                    .unwrap_or(" ");
                assert_eq!(
                    cell, " ",
                    "row {row} col {col} leaks transcript text beside the panel: {cell:?}"
                );
            }
        }
        let left = buffer
            .cell((area.x, row))
            .map(|cell| cell.symbol())
            .unwrap_or(" ");
        let right = buffer
            .cell((area.x + area.width - 1, row))
            .map(|cell| cell.symbol())
            .unwrap_or(" ");
        assert!(
            matches!(left, "│" | "┌" | "└"),
            "row {row} lost its left border: {left:?}"
        );
        assert!(
            matches!(right, "│" | "┐" | "┘"),
            "row {row} lost its right border: {right:?}"
        );
    }
}

/// An assistant message with one tool call, as the agent commits it.
fn committed_tool_round() -> Message {
    Message::assistant_with_tool_calls(
        "",
        vec![ToolCall::new("call_1", "read", "{\"path\":\"a.txt\"}")],
    )
}

#[test]
fn a_failed_request_keeps_executed_tool_results_in_the_context() {
    let mut app = tool_test_app();
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: committed_tool_round(),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "read", "{\"path\":\"a.txt\"}"),
        },
    );
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: Message::tool_result("call_1", "文件内容"),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_1".into(),
            name: "read".into(),
            output: "文件内容".into(),
            elapsed: Duration::from_millis(10),
        },
    );
    feed(
        &mut app,
        SessionEvent::Error {
            gen: 0,
            message: "模型请求失败：boom".into(),
        },
    );

    assert!(
        app.session
            .history()
            .iter()
            .any(|message| message.role == Role::Tool && message.content.contains("文件内容")),
        "the executed tool result must stay in the model context"
    );
    assert!(
        !app.session.is_streaming(),
        "the failed run must have ended"
    );
}

#[test]
fn cancelling_persists_after_the_cancellation_marker() {
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑一下".into()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: Message::user("跑一下"),
        },
    );
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: committed_tool_round(),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "read", "{\"path\":\"a.txt\"}"),
        },
    );
    feed(
        &mut app,
        SessionEvent::Delta {
            gen: 0,
            text: "partial".into(),
        },
    );

    app.cancel();

    // `save_session` is a no-op under cfg(test), so assert on the snapshot
    // it would have written: both the marker and the synthetic tool result
    // must already be there.
    let data = app.session_data().expect("session data");
    let assistant = data
        .messages
        .iter()
        .find(|message| message.role == "assistant")
        .expect("assistant message");
    assert!(
        assistant.content.contains("[已取消]"),
        "the saved snapshot must contain the cancellation marker: {assistant:?}"
    );
    assert!(
        app.session.history().iter().any(|message| {
            message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some("call_1")
                && message.content.contains("未完成")
        }),
        "the synthetic tool result must be saved as well"
    );
}

#[test]
fn cancelling_a_run_closes_unfinished_tool_calls() {
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: committed_tool_round(),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "read", "{\"path\":\"a.txt\"}"),
        },
    );

    app.cancel();

    // Every assistant tool call needs a matching tool result, or the next
    // request is rejected by strict providers.
    let assistant = app
        .session
        .history()
        .iter()
        .find(|message| !message.tool_calls.is_empty())
        .expect("committed assistant tool call");
    let call_id = assistant.tool_calls[0].id.clone();
    assert!(
        app.session
            .history()
            .iter()
            .any(|message| message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some(call_id.as_str())
                && message.content.contains("未完成")),
        "cancelled call must get a synthetic result: {:?}",
        app.session
            .history()
            .iter()
            .map(|message| (message.role, message.content.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        !app.session.is_streaming(),
        "the failed run must have ended"
    );
}

#[test]
fn skill_command_lists_and_toggles() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));

    app.handle_command("/skill list", &tx);
    assert!(
        app.messages
            .iter()
            .any(|entry| entry.content.contains("[x] alpha")),
        "list output missing: {:?}",
        app.messages
            .iter()
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
    );

    app.handle_command("/skill disable alpha", &tx);
    assert!(
        !app.services()
            .skills
            .lock()
            .expect("lock")
            .get("alpha")
            .expect("alpha")
            .enabled
    );
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("已禁用")));

    app.handle_command("/skill enable alpha", &tx);
    assert!(
        app.services()
            .skills
            .lock()
            .expect("lock")
            .get("alpha")
            .expect("alpha")
            .enabled
    );
}

#[test]
fn skill_panel_toggles_with_enter() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));

    app.handle_command("/skill", &tx);
    assert_eq!(app.skill_panel, Some(0), "panel opens with skills");
    let text = draw_text(&mut app);
    assert!(text.contains("[x]alpha"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(
        !app.services()
            .skills
            .lock()
            .expect("lock")
            .get("alpha")
            .expect("alpha")
            .enabled
    );
    let text = draw_text(&mut app);
    assert!(text.contains("[]alpha"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.skill_panel.is_none());
}

#[test]
fn skills_are_advertised_in_the_prompt_but_not_their_bodies() {
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    let system = app.effective_system();
    assert!(system.contains("## 技能（Skills）"), "{system}");
    assert!(system.contains("alpha"), "{system}");
    assert!(system.contains("甲技能"), "{system}");
    assert!(
        !system.contains("# 步骤"),
        "body must stay out of the prompt"
    );

    // Disabling removes it from the prompt and rebuilds the client.
    app.services()
        .skills
        .lock()
        .expect("lock")
        .set_enabled("alpha", false);
    assert!(!app.effective_system().contains("## 技能"));
}

/// A test app whose services carry one user-scope plugin that declares an MCP
/// server, plus the workspace and home that back it.
///
/// The plugin's server starts in the hub because `load_with` was given it; the
/// fixture never connects, so no process is spawned.
fn app_with_mcp_plugin(tag: &str) -> (App, std::path::PathBuf, std::path::PathBuf) {
    let base =
        std::env::temp_dir().join(format!("duckweed-plugin-ui-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let workspace = base.join("workspace");
    let home = base.join("home");
    let plugin = home.join(".duckweed").join("plugins").join("demo");
    std::fs::create_dir_all(&plugin).expect("plugin dir");
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name": "demo", "mcpServers": {"demo-srv": {"command": "true"}}}"#,
    )
    .expect("manifest");

    let mut app = tool_test_app();
    let mut services = duckweed_core::app::Services::empty();
    services.plugins = duckweed_core::app::services::Slot::new(
        duckweed_core::plugins::PluginRegistry::load(&workspace, &home, false),
    );
    services.mcp = Arc::new(duckweed_core::mcp::McpHub::load_with(
        &workspace,
        &home,
        false,
        services.plugins.get().mcp_servers(),
    ));
    app.session.set_services(Arc::new(services));
    app.workspace_root = workspace.clone();
    app.home = home.clone();
    (app, workspace, home)
}

fn mcp_server_names(app: &App) -> Vec<String> {
    app.services()
        .mcp
        .views()
        .into_iter()
        .map(|view| view.name)
        .collect()
}

/// The panel must run its plugin change through the shared use case, so the
/// outcome arrives as one `AppMsg::Extensions` instead of a local flash.
async fn next_extension_message(rx: &mut mpsc::Receiver<AppMsg>) -> Result<String, String> {
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("the front-end must run the shared extension use case")
        .expect("a message");
    let AppMsg::Extensions(result) = message else {
        panic!("the front-end sent an unexpected message");
    };
    result
}

#[tokio::test]
async fn the_plugin_panel_disables_a_plugin_and_drops_its_mcp_servers() {
    let (tx, mut rx) = mpsc::channel::<AppMsg>(8);
    let (mut app, workspace, _home) = app_with_mcp_plugin("panel-disable");
    assert_eq!(mcp_server_names(&app), vec!["demo-srv".to_string()]);

    app.handle_command("/plugin", &tx);
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");

    let message = next_extension_message(&mut rx).await.expect("disable");
    assert!(message.contains("已禁用"), "{message}");
    assert!(
        mcp_server_names(&app).is_empty(),
        "the panel must re-sync the MCP hub like /plugin disable does: {:?}",
        mcp_server_names(&app)
    );
    let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
}

#[tokio::test]
async fn the_plugin_panel_uninstall_drops_its_mcp_servers() {
    let (tx, mut rx) = mpsc::channel::<AppMsg>(8);
    let (mut app, workspace, _home) = app_with_mcp_plugin("panel-remove");

    app.handle_command("/plugin", &tx);
    // The first `u` only arms the confirmation; the second performs it.
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx)
        .expect("first u");
    assert!(app.panel_confirm.is_some(), "the first press only asks");
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), &tx)
        .expect("second u");

    let message = next_extension_message(&mut rx).await.expect("remove");
    assert!(message.contains("已删除"), "{message}");
    assert!(
        mcp_server_names(&app).is_empty(),
        "an uninstall must re-sync the MCP hub too: {:?}",
        mcp_server_names(&app)
    );
    let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
}

#[tokio::test]
async fn the_plugin_command_keeps_working_and_carries_the_same_line() {
    let (tx, mut rx) = mpsc::channel::<AppMsg>(8);
    let (mut app, workspace, _home) = app_with_mcp_plugin("command-disable");

    app.handle_command("/plugin disable demo", &tx);
    let message = next_extension_message(&mut rx).await.expect("disable");
    assert!(message.contains("插件 demo 已禁用"), "{message}");
    assert!(mcp_server_names(&app).is_empty());
    let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
}

#[tokio::test]
async fn skill_invocation_loads_the_body_into_the_conversation() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    set_skills(&mut app, skills_with("alpha", "甲技能"));
    app.handle_command("/skill alpha 先看入口", &tx);
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("已加载技能：alpha")));
}

#[test]
fn ctrl_g_opens_the_panel_and_arrows_select_children() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    let (first, _rx1) = started_msg("1-1", "recon");
    feed(&mut app, first);
    let (second, _rx2) = started_msg("1-2", "deps");
    feed(&mut app, second);

    app.on_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-g");
    assert_eq!(app.subagent_panel, Some(1), "newest child is selected");
    let text = draw_text(&mut app);
    assert!(text.contains("子代理"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &tx)
        .expect("up");
    assert_eq!(app.subagent_panel, Some(0));
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert_eq!(app.subagent_view, Some(0), "Enter opens the full view");
    assert!(app.subagent_panel.is_none());
    let text = draw_text(&mut app);
    assert!(text.contains("进展"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.subagent_view.is_none(), "Esc returns to the chat");

    app.on_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-g");
    assert!(app.subagent_panel.is_some());
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.subagent_panel.is_none(), "Esc closes the panel");
}

#[test]
fn the_full_view_queues_replies_and_the_panel_can_interrupt() {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let mut app = tool_test_app();
    let (msg, mut child_rx) = started_msg("1-1", "recon");
    feed(&mut app, msg);
    app.subagent_view = Some(0);

    for ch in "先看入口".chars() {
        app.on_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx)
            .expect("type");
    }
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("send");
    assert_eq!(
        child_rx.try_recv().expect("command"),
        duckweed_core::subagent::ChildCommand::Reply("先看入口".into())
    );
    assert!(app.subagents[0]
        .notes
        .iter()
        .any(|note| note.contains("先看入口")));
    assert!(app.subagent_view.is_some(), "sending keeps the view open");

    // The panel keeps a hard interrupt for one child.
    app.subagent_view = None;
    app.subagent_panel = Some(0);
    app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx)
        .expect("interrupt");
    assert_eq!(
        child_rx.try_recv().expect("command"),
        duckweed_core::subagent::ChildCommand::Interrupt
    );
}

/// Open the approval panel for one bash call; returns the input sender and
/// the decision receiver.
fn open_approval(
    app: &mut App,
    command: &str,
) -> (mpsc::Sender<AppMsg>, oneshot::Receiver<PermissionChoice>) {
    let (tx, _rx) = mpsc::channel::<AppMsg>(8);
    let (reply, decision) = oneshot::channel();
    feed(
        app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new(
                "call_1",
                "bash",
                serde_json::json!({ "command": command }).to_string(),
            ),
            reason: "删除操作需要你手动确认（删除选项（如 -delete））".into(),
            agent: None,
            reply,
        },
    );
    (tx, decision)
}

#[test]
fn approval_panel_shows_the_complete_command() {
    let mut app = tool_test_app();
    let command = format!(
        "for u in archives/137.html archives/180.html archives/96.html; do \
             curl -sS -o /dev/null -w '%{{http_code}}' $u; done && rm -f {}",
        "tail-marker-9f3a"
    );
    let _guard = open_approval(&mut app, &command);
    let text = draw_text_with_width(&mut app, 120);
    assert!(
        text.contains("curl-sS"),
        "the whole command must be rendered, not ellipsised: {text}"
    );
    assert!(
        text.contains("tail-marker-9f3a"),
        "the destructive tail must be visible: {text}"
    );
    assert!(text.contains("rm-f"), "{text}");
}

#[test]
fn approval_panel_keeps_option_rows_visible_with_a_long_command() {
    let mut app = tool_test_app();
    // 60 lines of command: far taller than the panel.
    let command: Vec<String> = (1..=60).map(|line| format!("echo LINE{line:02}")).collect();
    let _guard = open_approval(&mut app, &command.join("\n"));
    let text = draw_text_with_width(&mut app, 120);
    assert!(
        text.contains("允许一次"),
        "options must stay visible: {text}"
    );
    assert!(text.contains("拒绝"), "options must stay visible: {text}");
    assert!(
        text.contains("LINE01"),
        "command must start visible: {text}"
    );
}

#[test]
fn approval_panel_scrolls_for_long_commands() {
    let mut app = tool_test_app();
    let command: Vec<String> = (1..=40).map(|line| format!("echo LINE{line:02}")).collect();
    let command = command.join("\n");
    let (tx, _decision) = open_approval(&mut app, &command);

    let first = draw_text_with_width(&mut app, 120);
    assert!(first.contains("LINE01"), "{first}");

    for _ in 0..40 {
        app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), &tx)
            .expect("pagedown");
        let _ = draw_text_with_width(&mut app, 120);
    }
    let last = draw_text_with_width(&mut app, 120);
    assert!(
        last.contains("LINE40"),
        "PageDown must reach the tail: {last}"
    );
}

#[test]
fn approval_panel_allow_once_replies_and_clears() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let (reply, mut rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}"),
            reason: "手动模式：每次工具调用都需要确认".into(),
            agent: None,
            reply,
        },
    );
    assert!(app.pending_approval.is_some());
    let text = draw_text(&mut app);
    assert!(text.contains("需要审批"), "{text}");
    assert!(text.contains("$ls"), "{text}");
    assert!(text.contains("允许一次"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), &tx)
        .expect("allow");
    assert!(app.pending_approval.is_none());
    assert_eq!(
        rx.try_recv().expect("decision"),
        PermissionChoice::AllowOnce
    );
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("已允许")));
}

#[test]
fn approval_panel_escape_denies() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let (reply, mut rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"rm -rf /\"}"),
            reason: "测试".into(),
            agent: None,
            reply,
        },
    );
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("deny");
    assert!(app.pending_approval.is_none());
    assert_eq!(rx.try_recv().expect("decision"), PermissionChoice::Deny);
}

#[test]
fn approval_allow_always_is_remembered_by_the_gate() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    let call = ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}");
    let (reply, mut rx) = oneshot::channel();
    feed(
        &mut app,
        SessionEvent::PermissionRequest {
            gen: 0,
            call: call.clone(),
            reason: "测试".into(),
            agent: None,
            reply,
        },
    );
    app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx)
        .expect("allow always");
    assert_eq!(
        rx.try_recv().expect("decision"),
        PermissionChoice::AllowAlways
    );
    assert_eq!(
        app.permission_gate.check(&call, false),
        duckweed_core::permissions::Verdict::Allow,
        "gate remembers the session allow-list"
    );
}

#[test]
fn plan_mode_offers_approval_after_a_round() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.set_permission_mode(PermissionMode::Plan);
    app.messages.push(ChatEntry::new(
        RoleKind::Assistant,
        "实现计划：先重构权限层，再补测试与文档，最后跑一遍质量门禁。".repeat(3),
    ));
    feed(&mut app, SessionEvent::History { gen: 0 });
    assert!(app.plan_offer.is_some(), "plan offer must appear");
    let text = draw_text(&mut app);
    assert!(text.contains("计划待批准"), "{text}");
    assert!(text.contains("进入自动模式"), "{text}");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("keep planning");
    assert!(app.plan_offer.is_none());
    assert_eq!(app.mode(), PermissionMode::Plan);
}

#[test]
fn ctrl_t_toggles_native_and_app_mouse_modes() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    assert!(app.mouse_capture, "app mouse mode is the default");

    app.on_key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-t");
    assert!(!app.mouse_capture);
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("原生选择")));

    app.on_key(
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-t");
    assert!(app.mouse_capture);
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("应用模式")));
}

#[test]
fn transient_notices_stay_out_of_the_transcript() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑个命令".into()));
    push_tool_round(&mut app);
    let before = app.messages.len();
    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    assert_eq!(app.messages.len(), before, "no transcript entry added");
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("已展开")));
    let text = draw_text(&mut app);
    assert!(
        text.contains("已展开"),
        "notice shows in the corner: {text}"
    );
}

#[test]
fn cancelling_closes_running_tool_rows() {
    let mut app = tool_test_app();
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"sleep 30\"}"),
        },
    );
    app.close_running_tools("用户取消");
    let tool = app
        .messages
        .iter()
        .find_map(|entry| entry.tool.as_ref())
        .expect("tool row");
    assert!(tool.output.as_deref().unwrap_or("").contains("用户取消"));
    assert!(
        tool.started.is_none(),
        "a finished row must stop its live timer"
    );
}

#[test]
fn notices_expire_on_tick() {
    let mut app = tool_test_app();
    app.notice = Some(Notice {
        text: "稍后消失".into(),
        until: Instant::now() + Duration::from_secs(60),
    });
    app.on_tick();
    assert!(app.notice.is_some(), "fresh notice survives");
    app.notice = Some(Notice {
        text: "已过期".into(),
        until: Instant::now(),
    });
    app.on_tick();
    assert!(app.notice.is_none(), "expired notice is dropped");
}

#[test]
fn notice_is_truncated_to_the_status_bar_width() {
    let mut app = tool_test_app();
    app.notice = Some(Notice {
        text: "很长的提示".repeat(20),
        until: Instant::now() + Duration::from_secs(60),
    });
    let line = app.render_chat_status(80);
    assert!(
        line.width() <= 80,
        "status line overflows: {}",
        line.width()
    );
    assert!(line.spans.iter().any(|span| span.content.contains('…')));
}

#[test]
fn mouse_click_toggles_a_whole_tool_run() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    push_two_tool_rounds(&mut app);
    let _ = draw_text(&mut app);

    let hit = *app.tool_hits.first().expect("tool hit");
    assert_eq!(hit.run_len, 2);
    let area = app.messages_area.expect("message area");
    assert_eq!(app.scroll, 0);
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 2,
            row: area.y + hit.start as u16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: area.x + 2,
            row: area.y + hit.start as u16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    assert!(
        app.messages[hit.entry]
            .tool
            .as_ref()
            .is_some_and(|tool| tool.expanded),
        "first call expanded"
    );
    assert!(
        app.messages[hit.entry + 1]
            .tool
            .as_ref()
            .is_some_and(|tool| tool.expanded),
        "second call expanded with the run"
    );
}

#[test]
fn assistant_generation_time_sits_on_the_label_line() {
    let mut app = tool_test_app();
    let mut entry = ChatEntry::new(RoleKind::Assistant, "answer".into());
    entry.elapsed = Some(Duration::from_millis(1_500));
    app.messages.push(entry);
    let text = draw_text(&mut app);
    assert!(text.contains("Duckweed"), "{text}");
    assert!(text.contains("·生成用时1.5秒"), "{text}");
}

#[test]
fn tool_calls_are_collapsed_until_ctrl_o() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑个命令".into()));
    push_tool_round(&mut app);

    let collapsed = draw_text(&mut app);
    assert!(collapsed.contains("▸bash"), "{collapsed}");
    assert!(collapsed.contains("ls"), "{collapsed}");
    assert!(
        !collapsed.contains("stdout"),
        "output must stay hidden: {collapsed}"
    );

    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    let expanded = draw_text(&mut app);
    assert!(expanded.contains("▾bash"), "{expanded}");
    assert!(expanded.contains("stdout"), "{expanded}");
    assert!(expanded.contains("exit_code=0"), "{expanded}");
    assert!(expanded.contains("已展开1条工具调用"), "{expanded}");

    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    let collapsed_again = draw_text(&mut app);
    assert!(!collapsed_again.contains("stdout"), "{collapsed_again}");
}

#[test]
fn ctrl_o_state_applies_to_new_tool_entries() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_2", "read", "{\"path\":\"a.txt\"}"),
        },
    );
    let tool = app.messages.last().and_then(|entry| entry.tool.as_ref());
    assert_eq!(tool.map(|tool| tool.expanded), Some(true));
}

#[test]
fn mouse_click_toggles_a_single_tool_entry() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.messages
        .push(ChatEntry::new(RoleKind::User, "跑个命令".into()));
    push_tool_round(&mut app);
    let _ = draw_text(&mut app);

    let hit = *app.tool_hits.first().expect("tool hit");
    let area = app.messages_area.expect("message area");
    let scroll = app.scroll as usize;
    assert!(hit.start >= scroll, "tool line must be visible");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 2,
            row: area.y + (hit.start - scroll) as u16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    app.on_mouse(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: area.x + 2,
            row: area.y + (hit.start - scroll) as u16,
            modifiers: KeyModifiers::NONE,
        },
        &tx,
    )
    .expect("mouse");
    let tool = app.messages[hit.entry].tool.as_ref().expect("tool");
    assert!(tool.expanded, "clicking the tool line expands it");
    let text = draw_text(&mut app);
    assert!(text.contains("stdout"), "{text}");
}

#[test]
fn apply_session_restores_tool_details() {
    let mut app = tool_test_app();
    let cwd = std::env::current_dir().expect("cwd");
    app.apply_session(SessionData {
        version: session::VERSION,
        id: "s".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        created_at: 1,
        updated_at: 2,
        format: "openai-chat".into(),
        model: "m".into(),
        thinking: "off".into(),
        context_window: None,
        messages: vec![
            stored("user", "跑个命令"),
            StoredMessage {
                role: "tool".into(),
                content: String::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                tool: Some(session::StoredToolInfo {
                    name: "bash".into(),
                    arguments: "{\"command\":\"ls\"}".into(),
                    output: Some("exit_code=0\nstdout:\nhi".into()),
                    elapsed_ms: Some(1_200),
                }),
                reasoning: Vec::new(),
            },
        ],
        api_messages: vec![stored("user", "跑个命令")],
        usage: StoredUsage::default(),
    });

    let tool = app
        .messages
        .iter()
        .find_map(|entry| entry.tool.as_ref())
        .expect("tool record restored");
    assert_eq!(tool.name, "bash");
    assert!(tool.output.as_deref().unwrap_or("").contains("stdout"));
    assert_eq!(tool.elapsed, Some(Duration::from_millis(1_200)));
    assert!(!tool.expanded, "restored entries start collapsed");

    let collapsed = draw_text(&mut app);
    assert!(!collapsed.contains("stdout"), "{collapsed}");
    let (tx, _rx) = mpsc::channel(8);
    app.on_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-o");
    let expanded = draw_text(&mut app);
    assert!(expanded.contains("stdout"), "{expanded}");
}

#[test]
fn ctrl_c_is_completely_ignored() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.input.insert_str("draft");
    app.on_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("key");
    assert!(!app.quit, "Ctrl-C must not quit");
    assert_eq!(app.input.text(), "draft", "Ctrl-C must not touch the input");
}

#[test]
fn ctrl_d_needs_two_consecutive_presses() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

    app.on_key(ctrl_d, &tx).expect("first");
    assert!(!app.quit, "one Ctrl-D must not quit");
    assert!(app.quit_confirm.is_some());
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("再按一次 Ctrl-D")));

    app.on_key(ctrl_d, &tx).expect("second");
    assert!(app.quit, "two Ctrl-D presses must quit");
}

#[test]
fn another_key_or_a_timeout_cancels_the_pending_quit() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);

    // Any other key in between resets the confirmation.
    app.on_key(ctrl_d, &tx).expect("first");
    app.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &tx)
        .expect("other key");
    assert!(app.quit_confirm.is_none());
    app.on_key(ctrl_d, &tx).expect("again");
    assert!(!app.quit, "the two presses were not consecutive");

    // An expired window also resets it: the press only arms a new one.
    app.quit_confirm = Some(Instant::now() - Duration::from_secs(1));
    app.on_key(ctrl_d, &tx).expect("after expiry");
    assert!(!app.quit, "the window had expired");
    assert!(
        app.quit_confirm.is_some(),
        "a press after the window arms a fresh one"
    );

    // The tick drops an expired window, so a later press starts over.
    app.quit_confirm = Some(Instant::now() - Duration::from_secs(1));
    app.on_tick();
    assert!(app.quit_confirm.is_none());
}

#[test]
fn quit_commands_still_exit_immediately() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/quit", &tx);
    assert!(app.quit, "/quit must not ask for confirmation");

    // `/exit` has no palette row any more, but the alias still quits.
    let mut app = App::new(partial_complete()).expect("app");
    app.handle_command("/exit", &tx);
    assert!(app.quit, "/exit must keep working as a hidden alias");
}

#[test]
fn ctrl_x_stops_generation_and_marks_the_answer_cancelled() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "partial answer".into()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.on_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-x");
    assert!(!app.session.is_streaming());
    let entry = app.messages.last().expect("entry");
    assert!(entry.content.ends_with("[已取消]"), "{}", entry.content);
}

#[test]
fn the_input_box_stays_visible_and_editable_while_streaming() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());

    // Typing must land in the input state and be rendered, not swallowed by
    // a placeholder line.
    for ch in "先看入口".chars() {
        app.on_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx)
            .expect("type");
    }
    assert_eq!(app.input.text(), "先看入口");
    let text = draw_text(&mut app);
    assert!(
        text.contains("先看入口"),
        "typed text must be visible: {text}"
    );
    assert!(
        text.contains("生成中"),
        "state hint belongs to the title: {text}"
    );
    assert!(
        text.contains("Enter排队"),
        "the queue hint must be discoverable: {text}"
    );

    // Editing keys still work mid-run.
    app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &tx)
        .expect("backspace");
    assert_eq!(app.input.text(), "先看入");
}

#[test]
fn compacting_keeps_the_input_editable_but_refuses_to_send() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.session
        .force_state(duckweed_core::app::session::RunState::Compacting);
    app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE), &tx)
        .expect("type");
    assert_eq!(app.input.text(), "a");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("enter");
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("正在压缩")));
}

#[test]
fn typing_while_streaming_queues_and_esc_takes_it_back() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    let mut steer_rx = app.session.force_steer();

    for ch in "先看入口".chars() {
        app.on_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &tx)
            .expect("type");
    }
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx)
        .expect("queue");
    assert_eq!(app.queued, vec!["先看入口".to_string()]);
    assert!(app.session.is_streaming(), "queueing must not stop the run");
    assert_eq!(
        steer_rx.try_recv().expect("steer batch"),
        vec!["先看入口".to_string()]
    );

    // Esc takes the queued text back into the input instead of aborting.
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx)
        .expect("esc");
    assert!(app.session.is_streaming());
    assert!(app.queued.is_empty());
    assert_eq!(app.input.text(), "先看入口");
}

#[tokio::test]
async fn ctrl_s_interrupts_the_run_and_sends_the_draft() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    set_history(&mut app, vec![Message::user("查一下")]);
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.messages
        .push(ChatEntry::new(RoleKind::User, "查一下".into()));
    // The partial answer reaches the runtime as a delta, like in a real run;
    // the runtime keeps it for the cancellation.
    feed(
        &mut app,
        SessionEvent::Delta {
            gen: 0,
            text: "我正在查".into(),
        },
    );
    // Tool rows follow the partial answer in the transcript; the tracked
    // index keeps that answer in context even though it is not the last entry.
    app.messages.push(ChatEntry::tool(ToolRecord::new(
        "bash".into(),
        "{\"command\":\"ls\"}".into(),
        false,
    )));
    app.input.set_text("先看入口");

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    // A fresh run replaced the interrupted one and carries the draft.
    assert!(
        app.session.is_streaming(),
        "the new prompt starts its own run"
    );
    assert!(app.input.is_empty(), "the draft must move into the run");
    assert_eq!(
        app.session.history().last().expect("last").content,
        "先看入口"
    );
    // What the assistant streamed stays in the model context, marked as cut.
    let partial = app
        .session
        .history()
        .iter()
        .find(|message| message.role == Role::Assistant)
        .expect("partial answer in history");
    assert!(partial.content.contains("我正在查"), "{}", partial.content);
    assert!(!partial.content.contains("已取消"), "{}", partial.content);
    assert!(partial.content.contains("已打断"), "{}", partial.content);
    // The cancelled tool row is closed and the new prompt is visible.
    let tool = app
        .messages
        .iter()
        .rev()
        .find_map(|entry| entry.tool.as_ref())
        .expect("tool row");
    assert!(tool.output.as_deref().unwrap_or("").contains("未完成"));
    let user = app
        .messages
        .iter()
        .rev()
        .find(|entry| entry.role == RoleKind::User)
        .expect("new user entry");
    assert_eq!(user.content, "先看入口");
    assert!(
        app.round_assistant.is_none(),
        "tracking resets for the new run"
    );
}

#[tokio::test]
async fn send_now_without_text_leaves_the_run_running() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    assert!(
        app.session.is_streaming(),
        "nothing to send means nothing stops"
    );
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("没有要发送的内容")));
}

#[tokio::test]
async fn send_now_joins_queued_messages_and_the_draft_in_order() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.session.force_steer();
    app.queued = vec!["先看登录".into()];
    app.input.set_text("再看上传");

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    assert!(
        app.queued.is_empty(),
        "queued messages moved into the new turn"
    );
    let user = app
        .messages
        .iter()
        .rev()
        .find(|entry| entry.role == RoleKind::User)
        .expect("new user entry");
    assert_eq!(user.content, "先看登录\n\n再看上传");
    assert_eq!(
        app.session.history().last().expect("last").content,
        "先看登录\n\n再看上传"
    );
}

#[tokio::test]
async fn only_ctrl_s_sends_now_while_busy() {
    // Ctrl-S is the only send-now chord; Enter and the modifier variants that
    // some terminals report for it keep the queueing behaviour.
    for key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
    ] {
        let (tx, _rx) = mpsc::channel(8);
        let mut app = tool_test_app();
        app.session
            .force_state(duckweed_core::app::session::RunState::Streaming);
        app.stream_started = Some(Instant::now());
        let _steer_rx = app.session.force_steer();
        app.input.set_text("排队看看");
        app.on_key(key, &tx).expect("enter");
        assert!(app.session.is_streaming(), "Enter must keep the run alive");
        assert_eq!(app.queued, vec!["排队看看".to_string()]);
        assert!(
            !app.session
                .history()
                .iter()
                .any(|message| message.role == Role::User && message.content == "排队看看"),
            "Enter must only queue while busy"
        );
    }

    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.input.set_text("立即发");
    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-s");
    assert!(
        app.messages
            .iter()
            .any(|entry| entry.role == RoleKind::User && entry.content == "立即发"),
        "Ctrl-S must send the draft"
    );
    assert!(app.session.is_streaming(), "Ctrl-S starts the new run");
}

#[tokio::test]
async fn ctrl_s_while_idle_sends_like_enter() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.input.set_text("hello");

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    assert!(app.session.is_streaming());
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.role == RoleKind::User && entry.content == "hello"));
}

#[tokio::test]
async fn send_now_marks_only_the_answer_of_the_interrupted_round() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.messages
        .push(ChatEntry::new(RoleKind::User, "开始".into()));
    // Round 1 is already committed; round 2 is still streaming its text.
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: Message::assistant("第一轮结论"),
        },
    );
    feed(
        &mut app,
        SessionEvent::Delta {
            gen: 0,
            text: "第二轮写到一半".into(),
        },
    );
    app.input.set_text("换个方向");

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    let assistants: Vec<&str> = app
        .session
        .history()
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(assistants.len(), 2, "{assistants:?}");
    assert_eq!(assistants[0], "第一轮结论");
    assert!(assistants[1].contains("第二轮写到一半"), "{assistants:?}");
    assert!(assistants[1].contains("已打断"), "{assistants:?}");
}

#[tokio::test]
async fn send_now_does_not_duplicate_an_already_committed_answer() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = tool_test_app();
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    feed(
        &mut app,
        SessionEvent::Protocol {
            gen: 0,
            message: Message::assistant("上一轮已经答完"),
        },
    );
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "上一轮已经答完".into()));
    app.input.set_text("换个方向");

    app.on_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("send now");

    let committed: Vec<&Message> = app
        .session
        .history()
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .collect();
    assert_eq!(
        committed.len(),
        1,
        "the committed answer must not be appended twice"
    );
    assert!(!committed[0].content.contains("已打断"));
    assert_eq!(
        app.session.history().last().expect("last").content,
        "换个方向"
    );
}

#[test]
fn delivered_queue_entries_move_into_the_transcript() {
    let mut app = tool_test_app();
    app.queued = vec!["a".into(), "b".into()];
    feed(
        &mut app,
        SessionEvent::SteerConsumed {
            gen: 0,
            texts: vec!["a".into()],
        },
    );
    assert_eq!(app.queued, vec!["b".to_string()]);
    assert!(
        app.messages
            .iter()
            .any(|entry| entry.role == RoleKind::User && entry.content == "a"),
        "the delivered message must be visible in the transcript"
    );

    feed(
        &mut app,
        SessionEvent::SteerConsumed {
            gen: 0,
            texts: vec!["b".into()],
        },
    );
    assert!(app.queued.is_empty());
    assert_eq!(
        app.messages
            .iter()
            .filter(|entry| entry.role == RoleKind::User)
            .count(),
        2
    );
}

#[test]
fn unsent_queue_entries_are_restored_after_a_run() {
    let mut app = tool_test_app();
    app.queued = vec!["一".into(), "二".into()];
    app.finish_steering();
    assert_eq!(app.queued, vec!["一".to_string()]);
    assert_eq!(app.input.text(), "二");
    assert!(app
        .notice
        .as_ref()
        .is_some_and(|notice| notice.text.contains("未送达")));
}

#[test]
fn ctrl_c_does_not_stop_generation_either() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "answer".into()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.on_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &tx,
    )
    .expect("ctrl-c");
    assert!(
        app.session.is_streaming(),
        "Ctrl-C must be a no-op while streaming"
    );
    assert!(!app.quit);
    assert_eq!(
        app.messages.last().expect("entry").content,
        "answer",
        "Ctrl-C must not touch the message"
    );
}

#[test]
fn assistant_entry_shows_its_generation_time() {
    let mut app = App::new(partial_complete()).expect("app");
    let mut entry = ChatEntry::new(RoleKind::Assistant, "answer".into());
    entry.elapsed = Some(Duration::from_millis(1_500));
    app.messages.push(entry);
    let text = draw_text(&mut app);
    assert!(text.contains("生成用时"), "{text}");
    assert!(text.contains("1.5秒"), "{text}");
}

#[test]
fn round_finished_marks_the_last_assistant_entry() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, "answer".into()));
    feed(
        &mut app,
        SessionEvent::RoundFinished {
            gen: 0,
            elapsed: Duration::from_millis(2_500),
        },
    );
    assert_eq!(
        app.messages.last().expect("entry").elapsed,
        Some(Duration::from_millis(2_500))
    );
}

#[test]
fn round_without_text_reports_its_time_separately() {
    let mut app = App::new(partial_complete()).expect("app");
    app.push_system("🔧 调用工具 read".to_string());
    feed(
        &mut app,
        SessionEvent::RoundFinished {
            gen: 0,
            elapsed: Duration::from_millis(800),
        },
    );
    let entry = app.messages.last().expect("entry");
    assert!(matches!(entry.role, RoleKind::System));
    assert!(
        entry.content.contains("本轮模型请求用时"),
        "{}",
        entry.content
    );
    assert!(entry.content.contains("800 毫秒"), "{}", entry.content);
}

#[test]
fn tool_entries_show_elapsed_and_drive_the_live_timer() {
    let mut app = App::new(partial_complete()).expect("app");
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}"),
        },
    );
    assert_eq!(app.tool_started.as_deref(), Some("bash"));
    feed(
        &mut app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_1".into(),
            name: "bash".into(),
            output: "exit_code=0\nstdout:\nhi".into(),
            elapsed: Duration::from_millis(1_200),
        },
    );
    assert!(app.tool_started.is_none());
    let entry = app.messages.last().expect("entry");
    let tool = entry.tool.as_ref().expect("tool record");
    assert_eq!(tool.name, "bash");
    assert_eq!(tool.elapsed, Some(Duration::from_millis(1_200)));
    assert!(tool.output.as_deref().unwrap_or("").contains("exit_code=0"));
    let text = draw_text(&mut app);
    assert!(text.contains("▸bash"), "{text}");
    assert!(text.contains("1.2") || text.contains("1.2秒"), "{text}");
}

#[test]
fn running_tool_row_shows_a_live_timer() {
    let mut app = App::new(partial_complete()).expect("app");
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"sleep 30\"}"),
        },
    );
    let tool = app
        .messages
        .last_mut()
        .and_then(|entry| entry.tool.as_mut())
        .expect("tool record");
    tool.started = Some(Instant::now() - Duration::from_millis(3_200));
    let text = draw_text(&mut app);
    // The row itself keeps counting, next to "执行中…", like 思考中 does.
    assert!(text.contains("▸bash"), "{text}");
    assert!(text.contains("执行中…3."), "{text}");
}

#[test]
fn collapsed_tool_run_counts_the_running_call_too() {
    let mut app = App::new(partial_complete()).expect("app");
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_1", "bash", "{\"command\":\"ls\"}"),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolFinished {
            gen: 0,
            id: "call_1".into(),
            name: "bash".into(),
            output: "exit_code=0".into(),
            elapsed: Duration::from_millis(1_200),
        },
    );
    feed(
        &mut app,
        SessionEvent::ToolStarted {
            gen: 0,
            call: ToolCall::new("call_2", "bash", "{\"command\":\"sleep 30\"}"),
        },
    );
    let tool = app
        .messages
        .last_mut()
        .and_then(|entry| entry.tool.as_mut())
        .expect("tool record");
    tool.started = Some(Instant::now() - Duration::from_millis(800));
    let text = draw_text(&mut app);
    assert!(text.contains("2个工具调用"), "{text}");
    // 1.2 s finished plus 0.8 s of the call still running.
    assert!(text.contains("执行中…2."), "{text}");
}

#[test]
fn status_bar_names_the_running_tool_without_repeating_its_timer() {
    let mut app = App::new(partial_complete()).expect("app");
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now());
    app.tool_started = Some("bash".into());
    let line = app.render_chat_status(120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("执行 bash…"), "{text}");
    // The elapsed time belongs to the tool row, not to the status bar.
    assert!(!text.contains("秒") && !text.contains("毫秒"), "{text}");
}

#[test]
fn running_generation_shows_elapsed_next_to_the_thinking_label() {
    let mut app = App::new(partial_complete()).expect("app");
    app.messages
        .push(ChatEntry::new(RoleKind::Assistant, String::new()));
    app.session
        .force_state(duckweed_core::app::session::RunState::Streaming);
    app.stream_started = Some(Instant::now() - Duration::from_secs(3));
    let text = draw_text(&mut app);
    assert!(text.contains("思考中"), "{text}");
    assert!(text.contains("3."), "{text}");
    // The status bar itself no longer carries a generation timer.
    let status = app.render_chat_status(120);
    let status_text: String = status
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!status_text.contains("已用时"), "{status_text}");
}

#[test]
fn status_bar_puts_mode_left_and_hides_model_after_the_window() {
    let mut app = App::new(partial_complete()).expect("app");
    app.notice = None;
    let line = app.render_chat_status(120);
    let first = line.spans.first().expect("first span").content.as_ref();
    assert_eq!(first, "模式：自动", "mode must sit at the far left");
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains("空闲"), "idle label must be gone: {text}");
    assert!(text.contains(&app.model), "{text}");

    // After the window closes the model name and thinking level disappear.
    app.info_until = Some(Instant::now());
    let line = app.render_chat_status(120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!text.contains(&app.model), "{text}");
    assert!(!text.contains("思考："), "{text}");
    assert!(text.contains("模式：自动"), "{text}");
}

#[tokio::test]
async fn submitting_a_run_reopens_the_model_info_window() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.info_until = Some(Instant::now());
    assert!(!app.info_visible());
    app.input.set_text("hello");
    app.submit(&tx);
    assert!(app.session.is_streaming());
    assert!(app.info_visible(), "each run shows model + thinking again");
}

/// A hook set with one `UserPromptSubmit` command, loaded from a temp home.
fn prompt_hooks(tag: &str, command: &str) -> duckweed_core::hooks::Hooks {
    let root = std::env::temp_dir().join(format!("duckweed-hooks-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    // The hook command runs with this as its cwd, so it has to exist.
    std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
    std::fs::create_dir_all(home.join(".duckweed")).expect("hooks dir");
    std::fs::write(
        home.join(".duckweed/hooks.json"),
        serde_json::json!({
            "hooks": { "UserPromptSubmit": [{ "hooks": [{ "command": command }] }] }
        })
        .to_string(),
    )
    .expect("hooks.json");
    duckweed_core::hooks::Hooks::load(&root.join("workspace"), &home, false, Vec::new())
}

/// Give a test app its own hook configuration.
fn set_hooks(app: &mut App, hooks: duckweed_core::hooks::Hooks) {
    let services = duckweed_core::app::Services::empty();
    services.hooks.set(hooks);
    app.session.set_services(Arc::new(services));
}

#[tokio::test]
async fn a_blocking_prompt_hook_keeps_the_prompt_out_of_the_history() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    set_hooks(
        &mut app,
        prompt_hooks("block", "cat >/dev/null; echo '先读 README' >&2; exit 2"),
    );

    app.submit_text("帮我改代码".to_string(), &tx);
    assert!(app.hook_pending, "the prompt waits for its hook");
    let message = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("the hook answers off the UI thread")
        .expect("a message");
    app.on_message(message);

    assert!(!app.hook_pending);
    assert!(
        app.session.history().is_empty(),
        "a blocked prompt must not reach the protocol history"
    );
    assert!(app
        .messages
        .iter()
        .any(|entry| entry.content.contains("提示词被 Hooks 拒绝")));
}

#[tokio::test]
async fn a_prompt_hook_context_reaches_the_request() {
    let (tx, mut rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    set_hooks(
        &mut app,
        prompt_hooks("context", "cat >/dev/null; echo '提示词钩子上下文'"),
    );

    app.submit_text("帮我改代码".to_string(), &tx);
    let message = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("the hook answers off the UI thread")
        .expect("a message");
    app.on_message(message);

    assert!(!app.hook_pending);
    assert!(!app.session.history().is_empty(), "the prompt is committed");
    let system = app
        .session
        .client()
        .expect("client")
        .config()
        .system
        .clone()
        .unwrap_or_default();
    assert!(system.contains("提示词钩子上下文"), "{system}");
}

#[tokio::test]
async fn the_first_prompt_waits_for_the_session_start_hook() {
    let (tx, _rx) = mpsc::channel(8);
    let mut app = App::new(partial_complete()).expect("app");
    app.session_start_pending = true;

    app.submit_text("帮我改代码".to_string(), &tx);
    assert!(
        app.session.history().is_empty(),
        "the startup context must land before the first turn"
    );
    assert_eq!(
        app.input.text(),
        "帮我改代码",
        "the text goes back to the input box"
    );

    app.on_message(AppMsg::SessionStarted(Some("会话启动上下文".to_string())));
    assert!(!app.session_start_pending);
    assert!(app.session.history().is_empty());

    app.submit_text("帮我改代码".to_string(), &tx);
    assert!(
        !app.session.history().is_empty(),
        "the prompt is committed once the context arrives"
    );
    let system = app
        .session
        .client()
        .expect("client")
        .config()
        .system
        .clone()
        .unwrap_or_default();
    assert!(system.contains("会话启动上下文"), "{system}");
}

#[test]
fn models_error_moves_to_error_page() {
    let mut app = App::new(partial_missing_model()).expect("app");
    app.on_models(Err("boom".into()));
    let setup = app.setup.as_ref().expect("setup");
    assert_eq!(setup.step, SetupStep::ModelError);
    assert_eq!(setup.error.as_deref(), Some("boom"));
    let text = draw_text(&mut app);
    assert!(text.contains("获取模型列表失败"));
    assert!(text.contains("boom"));
}

/// A workspace with project-scoped MCP + skill config, plus an app whose
/// services carry the matching undecided trust and a temp home for the store.
fn trust_dialog_app() -> (App, std::path::PathBuf, std::path::PathBuf) {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("duckweed-trust-ui-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("project");
    let home = root.join("home");
    std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
    std::fs::write(workspace.join(".duckweed/mcp.json"), "{\"mcpServers\":{}}").expect("mcp");
    let skill = workspace.join(".duckweed/skills/demo");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: 演示技能\n---\n正文",
    )
    .expect("skill");

    let mut app = tool_test_app();
    let trust = duckweed_core::trust::ProjectTrust::evaluate(&workspace, &home);
    let registry = duckweed_core::skills::SkillRegistry::load_with_trust(
        &workspace,
        &home.join("skills.json"),
        &home,
        false,
    );
    let mut services = duckweed_core::app::Services::empty();
    services.trust.set(trust);
    services.skills = std::sync::Arc::new(std::sync::Mutex::new(registry));
    app.session.set_services(std::sync::Arc::new(services));
    app.workspace_root = workspace.clone();
    app.home = home.clone();
    app.start_trust_prompt();
    (app, workspace, home)
}

#[test]
fn the_trust_dialog_lists_the_project_resources() {
    let (mut app, workspace, _home) = trust_dialog_app();
    assert!(app.trust_prompt.is_some(), "a new workspace asks first");
    let text = draw_text(&mut app);
    assert!(text.contains("是否信任此目录"), "{text}");
    assert!(text.contains("mcp.json"), "{text}");
    assert!(text.contains("skills"), "{text}");
    assert!(text.contains("不信任"), "{text}");
    let _ = std::fs::remove_dir_all(workspace.parent().expect("root"));
}

#[test]
fn the_trust_dialog_blocks_typing_and_remembers_a_decline() {
    let (mut app, workspace, home) = trust_dialog_app();
    let (tx, _rx) = mpsc::channel(8);

    app.on_key(key(KeyCode::Char('x')), &tx).expect("key");
    assert!(app.input.text().is_empty(), "the dialog owns the keyboard");
    assert!(app.trust_prompt.is_some());

    app.on_key(key(KeyCode::Esc), &tx).expect("esc");
    assert!(app.trust_prompt.is_none());
    assert!(app.services().trust.get().status().contains("已选择不加载"));
    assert!(home.join(".duckweed/trusted_projects.json").is_file());
    let saved = duckweed_core::trust::ProjectTrust::evaluate(&workspace, &home);
    assert!(!saved.needs_prompt(), "the answer is remembered");
    let _ = std::fs::remove_dir_all(workspace.parent().expect("root"));
}

#[tokio::test]
async fn trusting_the_dialog_loads_project_resources() {
    let (mut app, workspace, _home) = trust_dialog_app();
    let (tx, mut rx) = mpsc::channel(8);

    app.on_key(key(KeyCode::Char('y')), &tx).expect("y");
    assert!(app.trust_prompt.is_none());
    assert!(app.services().trust.get().trusted());
    // The reload runs in the shared extension use case; wait for it to finish.
    let message = next_extension_message(&mut rx).await.expect("trust reload");
    assert!(message.contains("已信任本项目"), "{message}");
    assert!(
        app.services()
            .skills
            .lock()
            .expect("lock")
            .get("demo")
            .is_some(),
        "the project skill loads once the workspace is trusted"
    );
    assert!(app
        .services()
        .trust
        .get()
        .resources()
        .iter()
        .any(|resource| resource == ".duckweed/skills/"));
    let _ = std::fs::remove_dir_all(workspace.parent().expect("root"));
}

#[test]
fn a_memory_capture_receipt_appears_in_the_transcript() {
    let mut app = tool_test_app();
    feed(
        &mut app,
        SessionEvent::MemoryCaptured {
            gen: 0,
            epoch: 0,
            captured_upto: 0,
            saved: vec!["构建检查：提交前跑四个检查".into()],
            error: None,
            retryable: false,
        },
    );
    let text = draw_text(&mut app);
    assert!(text.contains("已自动记住1条"), "{text}");
}

#[test]
fn a_failed_memory_capture_reports_the_failure() {
    let mut app = tool_test_app();
    feed(
        &mut app,
        SessionEvent::MemoryCaptured {
            gen: 0,
            epoch: 0,
            captured_upto: 0,
            saved: Vec::new(),
            error: Some("endpoint down".into()),
            retryable: true,
        },
    );
    let text = draw_text(&mut app);
    assert!(text.contains("自动记忆未完成"), "{text}");
}

#[test]
fn the_memory_auto_command_toggles_capture_and_reports_the_state() {
    let mut app = tool_test_app();
    app.handle_memory_command(Some("auto"), "off".to_string());
    assert!(!app.session.auto_memory());
    app.handle_memory_command(Some("auto"), String::new());
    let text = draw_text(&mut app);
    assert!(text.contains("自动记忆：关闭"), "{text}");

    app.handle_memory_command(Some("auto"), "on".to_string());
    assert!(app.session.auto_memory());
}
