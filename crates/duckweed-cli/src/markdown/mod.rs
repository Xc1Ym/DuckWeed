//! Markdown rendering for chat messages.
//!
//! The layout follows the terminal Markdown component of pi
//! (`@earendil-works/pi-coding-agent`) with one deliberate exception: pi only
//! hides the `#` run on H1/H2 and prints `###` verbatim, which reads as raw
//! Markdown in a wide transcript, so every level drops it here. Headings are
//! bold (H1 underlined; H3+ is marked with `◆`/`·` so the depth stays
//! visible), fences keep their language label, tables are drawn with box
//! characters and shrink to the available width, quotes get a `│ ` border,
//! rules stop at 80 columns, link targets appear as ` (url)` when the text
//! differs, and HTML comments are hidden. Syntax highlighting is not
//! implemented yet.

use std::ops::Range;

use pulldown_cmark::Alignment;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

/// Colors for the Markdown elements.
///
/// The names mirror pi's `md*` theme keys so a future theme file can be mapped
/// without renaming anything.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MarkdownTheme {
    pub heading: Style,
    pub link: Style,
    pub link_url: Style,
    pub code: Style,
    pub code_block: Style,
    pub code_block_border: Style,
    pub quote: Style,
    pub quote_border: Style,
    pub hr: Style,
    pub list_bullet: Style,
}

impl Default for MarkdownTheme {
    fn default() -> Self {
        Self {
            heading: Style::default().fg(Color::Cyan),
            link: Style::default().fg(Color::LightBlue),
            link_url: Style::default().fg(Color::DarkGray),
            code: Style::default().fg(Color::Magenta),
            code_block: Style::default().fg(Color::Green),
            code_block_border: Style::default().fg(Color::DarkGray),
            quote: Style::default().fg(Color::Gray),
            quote_border: Style::default().fg(Color::DarkGray),
            hr: Style::default().fg(Color::DarkGray),
            list_bullet: Style::default().fg(Color::Magenta),
        }
    }
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

/// Which theme slot an inline run uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InlineRole {
    Text,
    Code,
    Link,
    LinkUrl,
    Muted,
}

#[derive(Clone, Debug, PartialEq)]
struct Inline {
    text: String,
    role: InlineRole,
    modifiers: Modifier,
}

impl Inline {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            role: InlineRole::Text,
            modifiers: Modifier::empty(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    Code {
        lang: Option<String>,
        lines: Vec<String>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Block>>,
    },
    Quote(Vec<Block>),
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
}

/// A top-level block plus its byte range in the source, used to keep the blank
/// lines the author wrote between blocks.
struct SpannedBlock {
    block: Block,
    span: Range<usize>,
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Render a message body into terminal lines.
pub(crate) fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    render_with(text, width, &MarkdownTheme::default())
}

/// Render with an explicit theme.
pub(crate) fn render_with(text: &str, width: usize, theme: &MarkdownTheme) -> Vec<Line<'static>> {
    let blocks = parse::parse(text);
    if blocks.is_empty() {
        return Vec::new();
    }
    let mut lines = render::render_spanned_blocks(text, &blocks, width.max(1), theme);
    // The transcript adds its own spacing between messages, so trailing blank
    // lines here would double the gap.
    while lines.last().is_some_and(|line| render::is_blank(line)) {
        lines.pop();
    }
    lines
}

mod parse;
mod render;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::render::width_of;
    use ratatui::text::Span;

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    fn render(text: &str, width: usize) -> Vec<String> {
        plain(&super::render(text, width))
    }

    fn style_of_first(lines: &[Line<'_>]) -> Style {
        lines[0].spans[0].style
    }

    #[test]
    fn renders_plain_paragraph() {
        assert_eq!(render("hello world", 40), vec!["hello world"]);
    }

    #[test]
    fn empty_input_renders_nothing() {
        for text in ["", "   ", "\n\n"] {
            assert!(super::render(text, 40).is_empty(), "{text:?}");
        }
    }

    #[test]
    fn headings_hide_their_hashes_and_mark_deep_levels() {
        let h1 = super::render("# Title", 40);
        assert_eq!(plain(&h1), vec!["Title"]);
        assert!(style_of_first(&h1).add_modifier.contains(Modifier::BOLD));
        assert!(style_of_first(&h1)
            .add_modifier
            .contains(Modifier::UNDERLINED));
        assert_eq!(style_of_first(&h1).fg, Some(Color::Cyan));

        let h2 = super::render("## Sub", 40);
        assert_eq!(plain(&h2), vec!["Sub"]);
        assert!(style_of_first(&h2).add_modifier.contains(Modifier::BOLD));
        assert!(!style_of_first(&h2)
            .add_modifier
            .contains(Modifier::UNDERLINED));

        let h3 = super::render("### Deep", 40);
        assert_eq!(plain(&h3), vec!["◆ Deep"]);
        assert!(style_of_first(&h3).add_modifier.contains(Modifier::BOLD));

        let h4 = super::render("#### Deeper", 40);
        assert_eq!(plain(&h4), vec!["· Deeper"]);

        let h5 = super::render("##### Deepest", 40);
        assert_eq!(plain(&h5), vec!["· Deepest"]);
        assert!(style_of_first(&h5).add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn report_headings_never_leak_a_hash_marker() {
        let lines = render("## 结论\n\n### 已确认\n\n- 一项", 60);
        assert_eq!(lines, vec!["结论", "", "◆ 已确认", "", "- 一项"]);
        assert!(lines.iter().all(|line| !line.contains('#')), "{lines:?}");
    }

    #[test]
    fn inline_styles_are_applied() {
        let lines = super::render("**bold** *italic* ~~gone~~ `code`", 80);
        let spans: Vec<&Span> = lines[0].spans.iter().collect();
        assert_eq!(spans[0].content, "bold");
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[2].content, "italic");
        assert!(spans[2].style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(spans[4].content, "gone");
        assert!(spans[4].style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(spans[6].content, "code");
        assert_eq!(spans[6].style.fg, Some(Color::Magenta));
    }

    #[test]
    fn code_block_keeps_fences_language_and_content() {
        let lines = render("```rust\nfn main() {}\nlet x = 1;\n```", 60);
        assert_eq!(
            lines,
            vec!["```rust", "  fn main() {}", "  let x = 1;", "```"]
        );
    }

    #[test]
    fn code_block_truncates_overlong_lines() {
        let lines = render("```\nabcdefghij\n```", 8);
        assert_eq!(lines, vec!["```", "  abcde…", "```"]);
    }

    #[test]
    fn unclosed_fence_still_renders_during_streaming() {
        let lines = render("```python\nprint(1)", 40);
        assert_eq!(lines, vec!["```python", "  print(1)", "```"]);
    }

    #[test]
    fn partial_closing_fence_is_trimmed_while_streaming() {
        // The closing fence is arriving: "``" must not become code content.
        let lines = render("```\nabc\n``", 40);
        assert_eq!(lines, vec!["```", "  abc", "```"]);
    }

    #[test]
    fn unordered_list_uses_markers_and_aligned_continuation() {
        let lines = render("- one\n- two", 40);
        assert_eq!(lines, vec!["- one", "- two"]);
        assert_eq!(
            style_of_first(&super::render("- one", 40)).fg,
            Some(Color::Magenta)
        );
    }

    #[test]
    fn ordered_list_honors_start_number() {
        let lines = render("3. three\n4. four", 40);
        assert_eq!(lines, vec!["3. three", "4. four"]);
    }

    #[test]
    fn task_list_markers_are_preserved() {
        let lines = render("- [x] done\n- [ ] todo", 40);
        assert_eq!(lines, vec!["- [x] done", "- [ ] todo"]);
    }

    #[test]
    fn nested_lists_are_indented_by_four_spaces() {
        let lines = render("- outer\n    - inner", 40);
        assert_eq!(lines, vec!["- outer", "    - inner"]);
    }

    #[test]
    fn long_list_item_wraps_with_continuation_indent() {
        let lines = render("- alpha beta gamma delta", 12);
        assert_eq!(lines, vec!["- alpha beta", "  gamma", "  delta"]);
    }

    #[test]
    fn blockquote_gets_a_border_and_italic_text() {
        let lines = super::render("> quoted text", 40);
        assert_eq!(plain(&lines), vec!["│ quoted text"]);
        let text_style = lines[0].spans[1].style;
        assert!(text_style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn blockquote_degrades_without_room_for_a_border() {
        let lines = render("> abc", 2);
        assert_eq!(lines, vec!["ab", "c"]);
    }

    #[test]
    fn rule_stops_at_eighty_columns() {
        let lines = render("---", 200);
        assert_eq!(lines, vec!["─".repeat(80)]);
    }

    #[test]
    fn links_show_the_target_only_when_the_text_differs() {
        assert_eq!(
            render("[docs](https://x.dev)", 80),
            vec!["docs (https://x.dev)"]
        );
        assert_eq!(
            render("[https://x.dev](https://x.dev)", 80),
            vec!["https://x.dev"]
        );
        assert_eq!(
            render("[mail me](mailto:a@b.c)", 80),
            vec!["mail me (mailto:a@b.c)"]
        );
        assert_eq!(render("[a@b.c](mailto:a@b.c)", 80), vec!["a@b.c"]);
    }

    #[test]
    fn html_comments_are_hidden_without_leaving_a_gap() {
        let lines = render("before\n\n<!-- note -->\n\nafter", 40);
        assert_eq!(lines, vec!["before", "", "after"]);
    }

    #[test]
    fn inline_html_is_kept_as_text() {
        assert_eq!(render("before <br> after", 80), vec!["before <br> after"]);
    }

    #[test]
    fn tables_draw_box_borders_and_bold_headers() {
        let lines = super::render("| a | b |\n|---|---|\n| 1 | 2 |", 40);
        let text = plain(&lines);
        assert_eq!(
            text,
            vec![
                "┌───┬───┐",
                "│ a │ b │",
                "├───┼───┤",
                "│ 1 │ 2 │",
                "└───┴───┘",
            ]
        );
        let header_cell = &lines[1].spans[2];
        assert_eq!(header_cell.content, "a");
        assert!(header_cell.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn tables_shrink_to_the_available_width() {
        let lines = render(
            "| first column | second column |\n|---|---|\n| value | other |",
            30,
        );
        for line in &lines {
            assert!(width_of(line) <= 30, "line too wide: {line:?}");
        }
    }

    #[test]
    fn narrow_tables_fall_back_to_header_value_lines() {
        let lines = render("| name | value |\n|---|---|\n| x | 1 |", 8);
        assert!(
            lines.iter().any(|line| line.contains("name: x")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.contains('│')), "{lines:?}");
    }

    #[test]
    fn wraps_long_words_character_by_character() {
        assert_eq!(render("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn wraps_cjk_by_display_width() {
        assert_eq!(render("你好世界", 4), vec!["你好", "世界"]);
    }

    #[test]
    fn keeps_the_authors_blank_lines_between_blocks() {
        // A list owns the blank line that follows it, so the gap must survive.
        assert_eq!(render("- a\n\n> quote", 40), vec!["- a", "", "│ quote"]);
        assert_eq!(render("- a\n\nafter", 40), vec!["- a", "", "after"]);
        assert_eq!(render("para\n\n- item", 40), vec!["para", "", "- item"]);
        // No blank line in the source means no gap in the output.
        assert_eq!(render("# head\ntext", 40), vec!["head", "text"]);
    }

    #[test]
    fn trims_trailing_spaces_and_keeps_one_blank_line_between_paragraphs() {
        let lines = render("first  \n\nsecond", 40);
        assert_eq!(lines, vec!["first", "", "second"]);
    }

    #[test]
    fn hard_breaks_split_lines() {
        assert_eq!(render("a  \nb", 40), vec!["a", "b"]);
    }

    #[test]
    fn images_render_their_alt_text() {
        assert_eq!(render("![cat](https://x/cat.png)", 80), vec!["[图片: cat]"]);
    }

    #[test]
    fn math_is_shown_raw() {
        assert_eq!(render("$a+b$", 40), vec!["$a+b$"]);
    }

    #[test]
    fn tiny_widths_do_not_panic() {
        for width in 0..4 {
            for text in [
                "# heading",
                "```\ncode\n```",
                "- item",
                "> quote",
                "| a |\n|---|\n| 1 |",
                "**bold**",
            ] {
                let lines = super::render(text, width);
                let _ = plain(&lines);
            }
        }
    }
}
