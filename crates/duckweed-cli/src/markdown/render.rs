//! Block model to terminal lines: headings, lists, quotes, tables, wrapping.

use std::ops::Range;

use pulldown_cmark::Alignment;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{Block, Inline, InlineRole, MarkdownTheme, SpannedBlock};

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

pub(super) fn render_spanned_blocks(
    source: &str,
    blocks: &[SpannedBlock],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, spanned) in blocks.iter().enumerate() {
        if index > 0 {
            let previous = &blocks[index - 1];
            if blank_line_between(source, &previous.span, &spanned.span) {
                lines.push(Line::from(""));
            }
        }
        lines.extend(render_block(&spanned.block, width, theme, Style::default()));
    }
    lines
}

/// True when the source between two top-level blocks contains a blank line.
fn blank_line_between(source: &str, previous: &Range<usize>, next: &Range<usize>) -> bool {
    // Block ranges include their surrounding newlines, and a list may even own
    // the blank line that follows it. Measure only the run of newlines between
    // the last visible character of one block and the first of the next.
    let previous_text = source.get(previous.clone()).unwrap_or_default();
    let next_text = source.get(next.clone()).unwrap_or_default();
    let start = previous.start + previous_text.trim_end().len();
    let end = next.start + (next_text.len() - next_text.trim_start().len());
    if end <= start || end > source.len() {
        return false;
    }
    source[start..end].matches('\n').count() >= 2
}

fn render_blocks(
    blocks: &[Block],
    width: usize,
    theme: &MarkdownTheme,
    base: Style,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            // Inside lists and quotes the source spacing is already handled by
            // the parser; keep a single blank line unless a list continues.
            lines.push(Line::from(""));
        }
        lines.extend(render_block(block, width, theme, base));
    }
    lines
}

fn render_block(
    block: &Block,
    width: usize,
    theme: &MarkdownTheme,
    base: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    match block {
        Block::Paragraph(inlines) => wrap_inlines(inlines, width, base, theme),
        Block::Heading { level, inlines } => render_heading(*level, inlines, width, theme),
        Block::Code { lang, lines } => render_code(lang.as_deref(), lines, width, theme),
        Block::List {
            ordered,
            start,
            items,
        } => render_list(*ordered, *start, items, 0, width, theme, base),
        Block::Quote(blocks) => render_quote(blocks, width, theme),
        Block::Table { aligns, head, rows } => render_table(aligns, head, rows, width, theme),
        Block::Rule => vec![Line::from(Span::styled(
            "─".repeat(width.min(80)),
            theme.hr,
        ))],
    }
}

fn render_heading(
    level: u8,
    inlines: &[Inline],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    // Terminals have no font sizes, so the level is carried by decoration
    // instead of the raw `#` run: H1 is underlined, H2 stays bold, and H3+
    // gets a marker glyph. Printing `###` (pi's choice) reads as unrendered
    // Markdown on a wide transcript, so every level drops the hashes.
    let (base, prefix) = match level {
        1 => (
            theme
                .heading
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            None,
        ),
        2 => (theme.heading.add_modifier(Modifier::BOLD), None),
        3 => (theme.heading.add_modifier(Modifier::BOLD), Some("◆ ")),
        4 => (theme.heading.add_modifier(Modifier::BOLD), Some("· ")),
        _ => (theme.heading.add_modifier(Modifier::ITALIC), Some("· ")),
    };
    let prefix_width = prefix.map(width_of).unwrap_or(0);
    let mut lines = wrap_inlines(inlines, width.saturating_sub(prefix_width), base, theme);
    if let Some(prefix) = prefix {
        let mut spans = vec![Span::styled(prefix.to_string(), base)];
        match lines.first_mut() {
            Some(first) => {
                spans.extend(std::mem::take(&mut first.spans));
                *first = Line::from(spans);
            }
            None => lines.push(Line::from(spans)),
        }
    }
    lines
}

fn render_code(
    lang: Option<&str>,
    lines: &[String],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(lines.len() + 2);
    let fence = format!("```{}", lang.unwrap_or_default());
    out.push(Line::from(Span::styled(
        truncate_with_ellipsis(&fence, width),
        theme.code_block_border,
    )));
    let content_width = width.saturating_sub(2).max(1);
    for line in lines {
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                truncate_with_ellipsis(line, content_width),
                theme.code_block,
            ),
        ]));
    }
    out.push(Line::from(Span::styled(
        truncate_with_ellipsis("```", width),
        theme.code_block_border,
    )));
    out
}

fn render_quote(blocks: &[Block], width: usize, theme: &MarkdownTheme) -> Vec<Line<'static>> {
    let base = theme.quote.add_modifier(Modifier::ITALIC);
    // Without room for "│ " the border would leave one column of content, and
    // nested quotes would wrap at width 1 and grow exponentially.
    if width < 3 {
        return render_blocks(blocks, width, theme, base);
    }
    let inner = render_blocks(blocks, width - 2, theme, base);
    inner
        .into_iter()
        .map(|mut line| {
            let mut spans = vec![Span::styled("│ ", theme.quote_border)];
            spans.append(&mut line.spans);
            Line::from(spans)
        })
        .collect()
}

fn render_list(
    ordered: bool,
    start: u64,
    items: &[Vec<Block>],
    depth: usize,
    width: usize,
    theme: &MarkdownTheme,
    base: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let indent = "    ".repeat(depth);
    let mut lines = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let marker = if ordered {
            format!("{}. ", start + index as u64)
        } else {
            "- ".to_string()
        };
        let first_prefix = format!("{indent}{marker}");
        let continuation = " ".repeat(width_of(&marker));
        let prefix_width = width_of(&first_prefix);
        let item_width = width.saturating_sub(prefix_width).max(1);
        let mut rendered = false;
        for block in item {
            match block {
                // A nested list carries its own indentation, so it is appended
                // without the parent item prefix.
                Block::List {
                    ordered,
                    start,
                    items,
                } => {
                    lines.extend(render_list(
                        *ordered,
                        *start,
                        items,
                        depth + 1,
                        width,
                        theme,
                        base,
                    ));
                    rendered = true;
                }
                other => {
                    let mut block_lines = render_block(other, item_width, theme, base);
                    while block_lines.last().is_some_and(|line| is_blank(line)) {
                        block_lines.pop();
                    }
                    for (line_index, mut line) in block_lines.into_iter().enumerate() {
                        let prefix = if !rendered && line_index == 0 {
                            first_prefix.clone()
                        } else {
                            format!("{indent}{continuation}")
                        };
                        let mut spans = vec![Span::styled(prefix, theme.list_bullet)];
                        spans.append(&mut line.spans);
                        lines.push(Line::from(spans));
                        rendered = true;
                    }
                }
            }
        }
        if !rendered {
            lines.push(Line::from(Span::styled(first_prefix, theme.list_bullet)));
        }
    }
    lines
}

fn render_table(
    aligns: &[Alignment],
    head: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    let columns = aligns
        .len()
        .max(head.len())
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return Vec::new();
    }

    let header: Vec<Vec<Inline>> = (0..columns)
        .map(|column| head.get(column).cloned().unwrap_or_default())
        .collect();
    let body: Vec<Vec<Vec<Inline>>> = rows
        .iter()
        .map(|row| {
            (0..columns)
                .map(|column| row.get(column).cloned().unwrap_or_default())
                .collect()
        })
        .collect();

    let plain =
        |cell: &Vec<Inline>| -> String { cell.iter().map(|inline| inline.text.as_str()).collect() };
    let mut natural = vec![1usize; columns];
    let mut min_words = vec![1usize; columns];
    for (column, cell) in header.iter().enumerate() {
        natural[column] = natural[column].max(width_of(&plain(cell)));
        min_words[column] = min_words[column].max(longest_word_width(&plain(cell)));
    }
    for row in &body {
        for (column, cell) in row.iter().enumerate() {
            natural[column] = natural[column].max(width_of(&plain(cell)));
            min_words[column] = min_words[column].max(longest_word_width(&plain(cell)));
        }
    }

    // "│ " before each column, " │" after it, plus the trailing "│".
    let border_overhead = columns * 3 + 1;
    let available = width.saturating_sub(border_overhead);
    if available < columns {
        return render_table_fallback(&header, &body, width, theme);
    }

    let mut min_widths = min_words.clone();
    if min_widths.iter().sum::<usize>() > available {
        // Not even the longest words fit: give every column one cell and
        // distribute the rest by how much each column wants.
        min_widths = vec![1; columns];
        let remaining = available.saturating_sub(columns);
        let weights: Vec<usize> = min_words.iter().map(|w| w.saturating_sub(1)).collect();
        let total_weight: usize = weights.iter().sum();
        let mut allocated = 0usize;
        for (width, weight) in min_widths.iter_mut().zip(&weights) {
            let growth = weight
                .saturating_mul(remaining)
                .checked_div(total_weight)
                .unwrap_or(0);
            *width += growth;
            allocated += growth;
        }
        let mut leftover = remaining.saturating_sub(allocated);
        for width in min_widths.iter_mut() {
            if leftover == 0 {
                break;
            }
            *width += 1;
            leftover -= 1;
        }
    }

    let natural_total: usize = natural.iter().sum::<usize>() + border_overhead;
    let widths: Vec<usize> = if natural_total <= width {
        (0..columns)
            .map(|column| natural[column].max(min_widths[column]))
            .collect()
    } else {
        let total_growth: usize = (0..columns)
            .map(|column| natural[column].saturating_sub(min_widths[column]))
            .sum();
        let extra = available.saturating_sub(min_widths.iter().sum::<usize>());
        let mut widths: Vec<usize> = (0..columns)
            .map(|column| {
                let delta = natural[column].saturating_sub(min_widths[column]);
                min_widths[column]
                    + delta
                        .saturating_mul(extra)
                        .checked_div(total_growth)
                        .unwrap_or(0)
            })
            .collect();
        let mut remaining = available.saturating_sub(widths.iter().sum::<usize>());
        while remaining > 0 {
            let mut grew = false;
            for column in 0..columns {
                if remaining == 0 {
                    break;
                }
                if widths[column] < natural[column] {
                    widths[column] += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        widths.iter().map(|width| (*width).max(1)).collect()
    };

    let cells: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
    let top = cells.join("─┬─");
    let middle = cells.join("─┼─");
    let bottom = cells.join("─┴─");
    let mut lines = vec![Line::from(format!("┌─{top}─┐"))];

    let header_lines: Vec<Vec<Line<'static>>> = header
        .iter()
        .zip(&widths)
        .map(|(cell, width)| table_cell_lines(cell, *width, theme))
        .collect();
    push_table_rows(&mut lines, &header_lines, &widths, aligns, true);
    lines.push(Line::from(format!("├─{middle}─┤")));

    for (index, row) in body.iter().enumerate() {
        let row_lines: Vec<Vec<Line<'static>>> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| table_cell_lines(cell, *width, theme))
            .collect();
        push_table_rows(&mut lines, &row_lines, &widths, aligns, false);
        if index + 1 < body.len() {
            lines.push(Line::from(format!("├─{middle}─┤")));
        }
    }

    lines.push(Line::from(format!("└─{bottom}─┘")));
    lines
}

/// Wrap one cell; an empty cell still occupies one line.
fn table_cell_lines(cell: &[Inline], width: usize, theme: &MarkdownTheme) -> Vec<Line<'static>> {
    let mut lines = wrap_inlines(cell, width.max(1), Style::default(), theme);
    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

/// Emit the wrapped lines of one table row, padding cells to the column width.
fn push_table_rows(
    lines: &mut Vec<Line<'static>>,
    cells: &[Vec<Line<'static>>],
    widths: &[usize],
    aligns: &[Alignment],
    header: bool,
) {
    let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
    for row_index in 0..height {
        let mut spans = vec![Span::raw("│")];
        for (column, width) in widths.iter().enumerate() {
            let cell_line = cells
                .get(column)
                .and_then(|cell| cell.get(row_index))
                .cloned()
                .unwrap_or_else(|| Line::from(""));
            let used = line_width(&cell_line);
            let pad = width.saturating_sub(used);
            let (left, right) = match aligns.get(column) {
                Some(Alignment::Right) => (pad, 0),
                Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                _ => (0, pad),
            };
            spans.push(Span::raw(" "));
            if left > 0 {
                spans.push(Span::raw(" ".repeat(left)));
            }
            for span in cell_line.spans {
                let style = if header {
                    span.style.add_modifier(Modifier::BOLD)
                } else {
                    span.style
                };
                spans.push(Span::styled(span.content.into_owned(), style));
            }
            if right > 0 {
                spans.push(Span::raw(" ".repeat(right)));
            }
            spans.push(Span::raw(" "));
            spans.push(Span::raw("│"));
        }
        lines.push(Line::from(spans));
    }
}

/// Very narrow tables lose their boxes and show one `header: cell` line per
/// cell instead of overflowing.
fn render_table_fallback(
    header: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    width: usize,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    let plain =
        |cell: &Vec<Inline>| -> String { cell.iter().map(|inline| inline.text.as_str()).collect() };
    let _ = theme;
    let mut lines = Vec::new();
    for row in rows {
        for (column, cell) in row.iter().enumerate() {
            let label = header.get(column).map(plain).unwrap_or_default();
            let value = plain(cell);
            let text = if label.is_empty() {
                value
            } else if value.is_empty() {
                label
            } else {
                format!("{label}: {value}")
            };
            if text.is_empty() {
                continue;
            }
            for line in wrap_plain(&text, width.max(1)) {
                lines.push(Line::from(line));
            }
        }
        lines.push(Line::from(""));
    }
    while lines.last().is_some_and(|line| is_blank(line)) {
        lines.pop();
    }
    lines
}

// ---------------------------------------------------------------------------
// Wrapping
// ---------------------------------------------------------------------------

fn style_for(inline: &Inline, base: Style, theme: &MarkdownTheme) -> Style {
    let style = match inline.role {
        InlineRole::Text => base,
        InlineRole::Code => theme.code,
        InlineRole::Link => theme.link.add_modifier(Modifier::UNDERLINED),
        InlineRole::LinkUrl | InlineRole::Muted => theme.link_url,
    };
    style.add_modifier(inline.modifiers)
}

enum Token {
    Space,
    Break,
    Chunk(String),
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for ch in text.chars() {
        if ch == '\n' {
            if !word.is_empty() {
                tokens.push(Token::Chunk(std::mem::take(&mut word)));
            }
            tokens.push(Token::Break);
        } else if ch.is_whitespace() {
            if !word.is_empty() {
                tokens.push(Token::Chunk(std::mem::take(&mut word)));
            }
            tokens.push(Token::Space);
        } else if is_wide(ch) {
            if !word.is_empty() {
                tokens.push(Token::Chunk(std::mem::take(&mut word)));
            }
            tokens.push(Token::Chunk(ch.to_string()));
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        tokens.push(Token::Chunk(word));
    }
    tokens
}

/// CJK and other double-width characters may break anywhere; Latin words may
/// not.
fn is_wide(ch: char) -> bool {
    ch.width().is_some_and(|width| width > 1)
}

fn wrap_inlines(
    inlines: &[Inline],
    width: usize,
    base: Style,
    theme: &MarkdownTheme,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;

    for inline in inlines {
        let style = style_for(inline, base, theme);
        for token in tokenize(&inline.text) {
            match token {
                Token::Break => {
                    flush_line(&mut lines, &mut current, &mut current_width);
                }
                Token::Space => {
                    if current_width + 1 > width {
                        flush_line(&mut lines, &mut current, &mut current_width);
                        continue;
                    }
                    push_span(&mut current, " ", style, &mut current_width);
                }
                Token::Chunk(chunk) => {
                    let chunk_width = width_of(&chunk);
                    if current_width + chunk_width <= width {
                        push_span(&mut current, &chunk, style, &mut current_width);
                    } else if chunk_width > width {
                        // A single word wider than the line is cut per char.
                        let mut piece = String::new();
                        for ch in chunk.chars() {
                            let ch_width = ch.width().unwrap_or(0);
                            if current_width + ch_width > width {
                                if !piece.is_empty() {
                                    push_span(&mut current, &piece, style, &mut current_width);
                                    piece.clear();
                                }
                                flush_line(&mut lines, &mut current, &mut current_width);
                            }
                            piece.push(ch);
                            current_width += ch_width;
                        }
                        if !piece.is_empty() {
                            push_span(&mut current, &piece, style, &mut current_width);
                        }
                    } else {
                        flush_line(&mut lines, &mut current, &mut current_width);
                        push_span(&mut current, &chunk, style, &mut current_width);
                    }
                }
            }
        }
    }
    if !current.is_empty() {
        flush_line(&mut lines, &mut current, &mut current_width);
    }
    lines.into_iter().map(Line::from).collect()
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style, width: &mut usize) {
    *width += width_of(text);
    spans.push(Span::styled(text.to_string(), style));
}

fn flush_line(
    lines: &mut Vec<Vec<Span<'static>>>,
    current: &mut Vec<Span<'static>>,
    width: &mut usize,
) {
    // Trailing spaces never reach the screen; drop them like pi's trimEnd.
    while let Some(last) = current.last_mut() {
        let trimmed = last.content.trim_end().to_string();
        if trimmed.is_empty() {
            current.pop();
        } else if trimmed.len() != last.content.len() {
            last.content = trimmed.into();
            break;
        } else {
            break;
        }
    }
    lines.push(std::mem::take(current));
    *width = 0;
}

/// Greedy word-aware wrap for plain strings (table fallback).
fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let break_line = |current: &mut String, current_width: &mut usize, lines: &mut Vec<String>| {
        let trimmed = current.trim_end().to_string();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
        current.clear();
        *current_width = 0;
    };
    for word in text.split_whitespace() {
        let word_width = width_of(word);
        let needed = if current.is_empty() {
            word_width
        } else {
            current_width + 1 + word_width
        };
        if needed > width && !current.is_empty() {
            break_line(&mut current, &mut current_width, &mut lines);
        }
        if word_width > width {
            // A single word wider than the line is cut per character.
            for ch in word.chars() {
                let ch_width = ch.width().unwrap_or(0);
                if current_width + ch_width > width && !current.is_empty() {
                    break_line(&mut current, &mut current_width, &mut lines);
                }
                current.push(ch);
                current_width += ch_width;
            }
            continue;
        }
        if !current.is_empty() {
            current.push(' ');
            current_width += 1;
        }
        current.push_str(word);
        current_width += word_width;
    }
    break_line(&mut current, &mut current_width, &mut lines);
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

pub(super) fn width_of(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| width_of(span.content.as_ref()))
        .sum()
}

pub(super) fn is_blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| span.content.trim().is_empty())
}

fn longest_word_width(text: &str) -> usize {
    text.split_whitespace()
        .map(width_of)
        .max()
        .unwrap_or(1)
        .clamp(1, 24)
}

fn truncate_with_ellipsis(text: &str, width: usize) -> String {
    if width_of(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > budget {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}
