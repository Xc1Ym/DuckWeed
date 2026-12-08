//! Generic floating panels: modal/selection panels, approval and plan offers,
//! command palette, input rendering helpers and the welcome logo.

use super::*;

use unicode_width::UnicodeWidthStr;

/// Display width of the widest command name. Palette rows put their hint one
/// cell after this column, so the list reads as one table. The vocabulary is
/// shared (`app::commands::COMMANDS`); only the terminal layout lives here.
pub(super) fn name_column() -> usize {
    duckweed_core::app::commands::COMMANDS
        .iter()
        .map(|(name, _)| name.width())
        .max()
        .unwrap_or(0)
}

/// One palette row: the name padded to the shared column, then the hint.
pub(super) fn row_text(name: &str, hint: &str) -> String {
    let padding = name_column().saturating_sub(name.width()) + 1;
    format!(" {name}{}{hint}", " ".repeat(padding))
}

/// Overlay a bordered panel just above the input box.
pub(super) fn draw_modal_panel(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    title: &str,
    lines: Vec<Line<'static>>,
) {
    let available = input_area.y.saturating_sub(message_area.y).max(3);
    let height = (lines.len() as u16 + 2).min(available);
    let width = input_area.width.clamp(50, 110).min(input_area.width);
    let area = Rect {
        x: input_area.x + input_area.width.saturating_sub(width) / 2,
        y: input_area.y.saturating_sub(height),
        width,
        height,
    };
    clear_panel_band(frame, area);
    let inner = width.saturating_sub(2) as usize;
    let lines: Vec<Line<'static>> = lines
        .into_iter()
        .map(|line| clip_line(line, inner))
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Black))
        .title(format!(" {} ", clip_title(title, width)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

pub(super) fn draw_approval_panel(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    pending: &PendingApproval,
    mode: PermissionMode,
    scroll: u16,
) -> u16 {
    // Same box as the list panel this detail was opened from: left-aligned and
    // the same width, so paging into an item does not shift or resize the UI.
    let width = input_area.width.clamp(30, 84);
    let inner = width.saturating_sub(2) as usize;
    let who = pending
        .agent
        .as_deref()
        .map(|agent| format!("子代理 {agent}"))
        .unwrap_or_else(|| "主 Agent".to_string());

    // Fixed header, scrollable body (full command + reason), fixed footer.
    let header: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            format!("来自：{who} · 工具：{}", pending.call.name),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    let mut body: Vec<Line<'static>> = Vec::new();
    for detail in duckweed_core::permissions::detail_lines(&pending.call) {
        for wrapped in wrap_text(&format!("  {detail}"), inner) {
            body.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(Color::White),
            )));
        }
    }
    body.push(Line::from(""));
    for wrapped in wrap_text(&format!("原因：{}", pending.reason), inner) {
        body.push(Line::from(Span::styled(
            wrapped,
            Style::default().fg(Color::Yellow),
        )));
    }

    let mut footer: Vec<Line<'static>> = Vec::new();
    for (index, option) in PendingApproval::OPTIONS.iter().enumerate() {
        let style = if index == pending.index {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        footer.push(Line::from(Span::styled(format!("  {option}"), style)));
    }
    footer.push(Line::from(""));
    let scrolled = scroll > 0;
    let hint = if scrolled {
        "↑/↓ 选择 · PageUp/PageDown 滚动 · Enter 确认 · y 允许 / a 始终允许 / n 拒绝".to_string()
    } else {
        "↑/↓ 选择 · Enter 确认 · y 允许一次 / a 始终允许 / n 拒绝 · Esc 拒绝".to_string()
    };
    footer.push(Line::from(Span::styled(
        clip_to_width(&hint, inner),
        Style::default().fg(Color::DarkGray),
    )));

    // Height: as much as the space allows, but the footer always fits.
    let available = input_area.y.saturating_sub(message_area.y).max(3) as usize;
    let height = (header.len() + body.len() + footer.len() + 2).min(available);
    let inner_height = height.saturating_sub(2);
    let footer_height = footer.len().min(inner_height.saturating_sub(2));
    let header_height = header
        .len()
        .min(inner_height.saturating_sub(footer_height + 1));
    let body_height = inner_height
        .saturating_sub(header_height + footer_height)
        .max(1);
    let max_scroll = body.len().saturating_sub(body_height) as u16;
    let scroll = scroll.min(max_scroll);

    let mut lines: Vec<Line<'static>> = header.into_iter().take(header_height).collect();
    lines.extend(body.into_iter().skip(scroll as usize).take(body_height));
    let footer_skip = footer.len().saturating_sub(footer_height);
    lines.extend(footer.into_iter().skip(footer_skip));

    let area = Rect {
        x: input_area.x + input_area.width.saturating_sub(width) / 2,
        y: input_area.y.saturating_sub(height as u16),
        width,
        height: height as u16,
    };
    clear_panel_band(frame, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .style(Style::default().bg(Color::Black))
        .title(format!(
            " {} ",
            clip_title(&format!("需要审批 · 模式：{}", mode.label()), width)
        ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
    scroll
}

pub(super) fn draw_plan_panel(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    offer: &PlanOffer,
) {
    let mut lines = vec![
        Line::from(Span::styled(
            "计划已生成（当前为只读的计划模式）",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for (index, option) in PlanOffer::OPTIONS.iter().enumerate() {
        let style = if index == offer.index {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(format!("  {option}"), style)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "↑/↓ 选择 · Enter 确认 · PageUp/PageDown 查看上方计划 · 1 自动 / 2 接受编辑 / 3 继续规划 · Esc 继续规划",
        Style::default().fg(Color::DarkGray),
    )));
    draw_modal_panel(frame, message_area, input_area, " 计划待批准 ", lines);
}

pub(super) fn draw_selection_panel(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    title: &str,
    items: &[(String, String)],
    selected: usize,
) -> Option<(Rect, usize)> {
    let available = input_area.y.saturating_sub(message_area.y).max(3);
    let height = (items.len() as u16 + 2).min(available);
    let y = input_area.y.saturating_sub(height);
    let width = input_area.width.clamp(30, 84);
    let area = Rect {
        x: input_area.x,
        y,
        width,
        height,
    };
    clear_panel_band(frame, area);
    let visible = height.saturating_sub(2) as usize;
    let start = if items.len() <= visible {
        0
    } else {
        selected
            .saturating_sub(visible / 2)
            .min(items.len().saturating_sub(visible))
    };
    let inner = width.saturating_sub(2) as usize;
    // Name and hint share the row: the name gets a fixed column, the hint takes
    // the rest, and both are clipped so nothing crosses the border.
    let name_width = inner.min(24);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (index, (name, hint)) in items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible.min(items.len().saturating_sub(start)))
    {
        let style = if index == selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let name = clip_to_width(name, name_width.saturating_sub(2));
        let name_padding = name_width.saturating_sub(name.width());
        let hint_width = inner.saturating_sub(name_width + 1);
        let hint = clip_to_width(hint, hint_width);
        let text = if hint.is_empty() {
            format!(" {name}")
        } else {
            format!(" {name}{}{}", " ".repeat(name_padding), hint)
        };
        lines.push(clip_line(Line::from(Span::styled(text, style)), inner));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Black))
        .title(format!(" {} ", clip_title(title, width)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
    Some((area, start))
}

/// Read-only scrollable text panel for "open one item" actions (a memory note,
/// a search result).
///
/// The content becomes the dialog itself instead of a transcript block: a
/// floating list panel covers the transcript's last rows, so text pushed there
/// while the list is open would be invisible. Returns the scroll offset clamped
/// to the content so the caller can store it without drifting past the end.
pub(super) fn draw_text_panel(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    title: &str,
    lines: &[String],
    scroll: u16,
) -> u16 {
    let width = input_area.width.clamp(50, 110).min(input_area.width);
    let inner = width.saturating_sub(2) as usize;
    let wrapped_lines: Vec<Line<'static>> = lines
        .iter()
        .flat_map(|line| wrap_text(line, inner))
        .map(|line| Line::from(Span::raw(line)))
        .collect();
    let available = input_area.y.saturating_sub(message_area.y).max(3);
    let line_count = wrapped_lines.len().min(u16::MAX as usize) as u16;
    let height = (line_count + 2).clamp(3, available);
    let area = Rect {
        x: input_area.x,
        y: input_area.y.saturating_sub(height),
        width,
        height,
    };
    let body = height.saturating_sub(2) as usize;
    let max_scroll = wrapped_lines
        .len()
        .saturating_sub(body)
        .min(u16::MAX as usize) as u16;
    let scroll = scroll.min(max_scroll);
    clear_panel_band(frame, area);
    let hint = if max_scroll == 0 {
        " Esc 返回 ".to_string()
    } else {
        let last = (scroll as usize + body).min(wrapped_lines.len());
        format!(" {}-{last}/{} · Esc 返回 ", scroll + 1, wrapped_lines.len())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Black))
        .title(format!(" {} ", clip_title(title, width)))
        .title_bottom(
            Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))).right_aligned(),
        );
    frame.render_widget(
        Paragraph::new(wrapped_lines)
            .block(block)
            .scroll((scroll, 0)),
        area,
    );
    scroll
}

/// 256-colour red ramp from light to dark, used for the logo tagline.
///
/// Indexed colours keep the gradient readable on terminals without true colour
/// support, which is why the ramp is not expressed as RGB.
pub(super) const RED_RAMP: [u8; 6] = [210, 203, 196, 160, 124, 88];

/// Render `text` as one span per character, walking [`RED_RAMP`] so the colour
/// fades from light red on the left to dark red on the right.
pub(super) fn red_gradient(text: &str) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let Some(last) = chars.len().checked_sub(1) else {
        return Vec::new();
    };
    let stops = RED_RAMP.len() - 1;
    chars
        .into_iter()
        .enumerate()
        .map(|(index, ch)| {
            // Rounded interpolation keeps neighbouring characters distinct.
            let stop = (index * stops + last / 2) / last.max(1);
            Span::styled(
                ch.to_string(),
                Style::default().fg(Color::Indexed(RED_RAMP[stop.min(stops)])),
            )
        })
        .collect()
}

/// Width at which the harness line moves into the blank space right of the art
/// instead of sitting under it. The widest right-hand line ends at column 68;
/// the margin keeps it clear of the terminal edge on an 80-column window.
const LOGO_WIDE_MIN_WIDTH: usize = 72;

/// Column the harness line and motto start at when they sit right of the art.
/// The widest art row ends at column 30, so this leaves a visible gap.
const LOGO_BRAND_COLUMN: usize = 36;

/// Columns between the wordmark and the tail art on the 浮萍 row. The version
/// trails the name inside this pocket: the padding shrinks by the version's
/// width, so the tail keeps the column the wordmark row aligns it with.
const LOGO_VERSION_POCKET: usize = 10;

/// Version the welcome screen shows under the wordmark.
///
/// It comes from `Cargo.toml` rather than a second hand-maintained constant:
/// the release workflow rejects a tag that is not `v<workspace version>`, so a
/// version bump for a release updates this line automatically.
pub(super) fn duckweed_version() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Welcome logo: the duck art with the wordmark above the waterline and the
/// harness line and motto either to the right of the art or below it.
pub(super) fn duckweed_logo(width: usize) -> Vec<Line<'static>> {
    let green_light = Style::default().fg(Color::Indexed(157));
    let green = Style::default().fg(Color::Indexed(114));
    let green_mid = Style::default().fg(Color::Indexed(78));
    let green_dark = Style::default().fg(Color::Indexed(35));
    let eye = Style::default().fg(Color::Indexed(16));
    let water = Style::default().fg(Color::Indexed(45));
    let gray = Style::default().fg(Color::Indexed(245));

    let word: Vec<Span<'static>> = [
        ("D", Color::Indexed(157)),
        ("u", Color::Indexed(120)),
        ("c", Color::Indexed(114)),
        ("k", Color::Indexed(78)),
        ("w", Color::Indexed(114)),
        ("e", Color::Indexed(120)),
        ("e", Color::Indexed(157)),
        ("d", Color::Indexed(35)),
    ]
    .into_iter()
    .map(|(letter, color)| {
        Span::styled(
            letter,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    })
    .collect();

    // Rows 0-14 are the picture. Rows 9-10 leave the gap left of the tail, just
    // above the waterline (row 11): the wordmark sits there, so the name is
    // over the water and the harness line stays under it.
    let mut lines: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            r#"                     .-""""-."#,
            green_light,
        )),
        Line::from(Span::styled(
            r#"                   .'        '."#,
            green_light,
        )),
        Line::from(vec![
            Span::styled(r#"      .------.    /      "#, green_light),
            Span::styled("_", eye),
            Span::styled(r#"     \"#, green_light),
        ]),
        Line::from(Span::styled(r#"    .'        '. |     .'      |"#, green)),
        Line::from(Span::styled(r#"   /    `-._    \ \  .'       /"#, green)),
        Line::from(Span::styled(r#"   \        `-._ \_\/      _.'"#, green_mid)),
        Line::from(Span::styled(r#"    '._         _.'  '----'"#, green_mid)),
        Line::from(Span::styled(r#"       '-------' \   .-----. "#, green)),
        Line::from(Span::styled(r#"                  \.'       '."#, green)),
        Line::from({
            let mut spans = vec![Span::raw("    ")];
            spans.extend(word.clone());
            // Pad to the tail's column so the wordmark and the art stay clear.
            spans.push(Span::raw(" ".repeat(7)));
            spans.push(Span::styled(r#"\_.--'     )"#, green));
            spans
        }),
        Line::from({
            let version = duckweed_version();
            let mut spans = vec![
                Span::raw("    "),
                Span::styled("浮萍", green),
                // Secondary text: the name stays the loud part of the visual.
                Span::styled(format!(" {version}"), gray),
            ];
            let used = version.as_str().width() + 1;
            spans.push(Span::raw(
                " ".repeat(LOGO_VERSION_POCKET.saturating_sub(used).max(1)),
            ));
            spans.push(Span::styled(r#"/  '.___.-'"#, green_mid));
            spans
        }),
        Line::from(vec![
            Span::styled(r#"   ~ ~ ~ ~ ~ ~ ~ "#, water),
            Span::styled("/", green_dark),
            Span::styled(r#" ~ ~ ~ ~ ~ ~"#, water),
        ]),
        Line::from(Span::styled("                (", green_dark)),
        Line::from(Span::styled(r#"                 \"#, green_dark)),
        Line::from(Span::styled("                  `. ", green_dark)),
    ];

    // The harness line is the loudest text in the welcome block, so give it
    // bold on top of the red gradient; grey keeps the motto as its footer
    // instead of competing with it.
    let harness: Vec<Span<'static>> = red_gradient("AI Red-Team Harness")
        .into_iter()
        .map(|mut span| {
            span.style = span.style.add_modifier(Modifier::BOLD);
            span
        })
        .collect();
    let motto = vec![Span::styled("风起于青萍之末，浪成于微澜之间。", gray)];
    let brand = [harness, motto];

    if width >= LOGO_WIDE_MIN_WIDTH {
        // Blank space right of the duck: start both lines at one column so
        // they share a left edge and stay clear of the art.
        for (line, spans) in lines[6..=7].iter_mut().zip(brand) {
            let pad = LOGO_BRAND_COLUMN.saturating_sub(line.width()).max(2);
            line.spans.push(Span::raw(" ".repeat(pad)));
            line.spans.extend(spans);
        }
    } else {
        lines.push(Line::from(""));
        for spans in brand {
            let mut line = vec![Span::raw("    ")];
            line.extend(spans);
            lines.push(Line::from(line));
        }
    }
    lines.push(Line::from(""));
    lines
}

/// Title of the slash-command palette. It also sets the width floor: the box
/// never gets narrower than the key hints it has to show.
const COMMAND_PALETTE_TITLE: &str = "命令（↑/↓ 选择，Enter 执行，Esc 取消）";

/// Rows the palette shows at once. A longer list scrolls with ↑/↓ so the panel
/// stays short instead of covering the transcript.
const COMMAND_PALETTE_ROWS: usize = 4;

pub(super) fn draw_command_palette(
    frame: &mut Frame,
    message_area: Rect,
    input_area: Rect,
    matches: &[usize],
    selected: usize,
) -> Option<(Rect, usize)> {
    // Hug the table instead of stretching to the input width: the hints are
    // short, so a wide empty panel reads worse than a compact one.
    let rows: Vec<String> = matches
        .iter()
        .map(|index| {
            let (name, hint) = duckweed_core::app::commands::COMMANDS[*index];
            row_text(name, hint)
        })
        .collect();
    let widest_row = rows.iter().map(|row| row.width()).max().unwrap_or(0);
    // The title is drawn as ` text ` on the top border, so its padding counts
    // against the inner width as well.
    let needed = widest_row.max(COMMAND_PALETTE_TITLE.width() + 2) + 2;
    let width = (needed as u16).clamp(24, 60).min(input_area.width);
    let available = input_area.y.saturating_sub(message_area.y).max(3);
    let height = (matches.len().min(COMMAND_PALETTE_ROWS) as u16 + 2).min(available);
    let shown = height.saturating_sub(2) as usize;
    let y = input_area.y.saturating_sub(height);
    let area = Rect {
        x: input_area.x,
        y,
        width,
        height,
    };
    clear_panel_band(frame, area);
    // Keep the selection inside the window; the list itself stops at the
    // edges instead of wrapping.
    let start = if matches.len() <= shown {
        0
    } else {
        selected
            .saturating_sub(shown / 2)
            .min(matches.len() - shown)
    };
    let inner = width.saturating_sub(2) as usize;
    let lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .skip(start)
        .take(shown)
        .map(|(position, row)| {
            let style = if position == selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            // Clip first, then pad: the highlight bar then spans the whole row
            // instead of stopping after the text.
            let text = clip_to_width(row, inner);
            let padded = format!("{text}{}", " ".repeat(inner.saturating_sub(text.width())));
            Line::from(Span::styled(padded, style))
        })
        .collect();
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .style(Style::default().bg(Color::Black))
        .title(format!(
            " {} ",
            // `clip_title` keeps two cells free for the corners; the spaces
            // this call adds need their own two cells.
            clip_title(COMMAND_PALETTE_TITLE, width.saturating_sub(2))
        ));
    if matches.len() > shown {
        // Quiet position counter: the window is short, so say where it sits.
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" {}-{}/{} ", start + 1, start + shown, matches.len()),
                Style::default().fg(Color::DarkGray),
            ))
            .right_aligned(),
        );
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
    // `start` lets a click on a row resolve to the command behind it.
    Some((area, start))
}

pub(super) fn render_input(input: &InputState, width: usize) -> (Line<'static>, u16) {
    let available = width.max(4);
    let (before, before_width) = input.visible_before(available.saturating_sub(1));
    let after = input.text_after_cursor();
    // Width-aware: wide characters must not push the line past the box.
    let budget = available.saturating_sub(before_width + 1);
    let mut remaining = String::new();
    let mut used = 0usize;
    for ch in after.chars() {
        let width = crate::input::display_width(&ch.to_string());
        if used + width > budget {
            break;
        }
        remaining.push(ch);
        used += width;
    }
    let line = Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::DarkGray)),
        Span::raw(before),
        Span::raw(remaining),
    ]);
    (line, (before_width + 2) as u16)
}

pub(super) fn render_secret_input(input: &InputState, width: usize) -> (Line<'static>, u16) {
    let length = input.len();
    let cursor = input.cursor();
    let available = width.max(4);
    let before = "*".repeat(cursor.min(available.saturating_sub(1)));
    let after = "*".repeat(length.saturating_sub(cursor + 1).min(available));
    let line = Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::DarkGray)),
        Span::raw(before),
        Span::raw(after),
    ]);
    (line, (cursor + 2) as u16)
}

pub(super) fn render_input_with_placeholder(
    input: &InputState,
    width: usize,
    placeholder: &str,
) -> (Line<'static>, u16) {
    if input.is_empty() {
        let available = width.max(4).saturating_sub(2);
        let shown: String = placeholder.chars().take(available).collect();
        let line = Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::DarkGray)),
            Span::styled(shown, Style::default().fg(Color::DarkGray)),
        ]);
        (line, 2)
    } else {
        render_input(input, width)
    }
}

pub(super) fn render_secret_input_with_placeholder(
    input: &InputState,
    width: usize,
    placeholder: &str,
) -> (Line<'static>, u16) {
    if input.is_empty() {
        let available = width.max(4).saturating_sub(2);
        let shown: String = placeholder.chars().take(available).collect();
        let line = Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::DarkGray)),
            Span::styled(shown, Style::default().fg(Color::DarkGray)),
        ]);
        (line, 2)
    } else {
        render_secret_input(input, width)
    }
}

pub(super) fn place_cursor(frame: &mut Frame, area: Rect, offset: u16) {
    let x = (area.x + 1 + offset).min(area.x + area.width.saturating_sub(2));
    let y = area.y + 1;
    frame.set_cursor_position(Position::new(x, y));
}
