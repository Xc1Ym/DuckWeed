//! Markdown event stream to block model.

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::Modifier;

use super::{Block, Inline, InlineRole, SpannedBlock};

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn parser_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

pub(super) fn parse(text: &str) -> Vec<SpannedBlock> {
    let mut builder = Builder::default();
    for (event, range) in Parser::new_ext(text, parser_options()).into_offset_iter() {
        builder.event(event, range);
    }
    builder.finish()
}

#[derive(Default)]
struct Builder {
    root: Vec<SpannedBlock>,
    frames: Vec<Frame>,
    inline: Vec<Inline>,
    styles: Vec<Modifier>,
    code: Option<CodeBuf>,
    html: Option<String>,
    table: Option<TableBuf>,
    links: Vec<LinkBuf>,
    images: Vec<ImageBuf>,
    heading: Option<u8>,
    /// Start offset and `root` length captured when the open top-level block
    /// began, so its span can be attached when it ends.
    root_start: Option<(usize, usize)>,
}

enum Frame {
    Quote {
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Block>>,
    },
    Item {
        blocks: Vec<Block>,
    },
}

struct CodeBuf {
    lang: Option<String>,
    text: String,
}

struct LinkBuf {
    dest: String,
    text: String,
}

struct ImageBuf {
    dest: String,
    alt: String,
}

struct TableBuf {
    aligns: Vec<Alignment>,
    head_cells: Vec<Vec<Inline>>,
    head: Vec<Vec<Inline>>,
    row: Vec<Vec<Inline>>,
    rows: Vec<Vec<Vec<Inline>>>,
    in_head: bool,
}

impl Builder {
    fn event(&mut self, event: Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.start(tag, range.start),
            Event::End(tag) => self.end(tag, range.end),
            Event::Text(text) => self.text(&text),
            Event::Code(text) => self.push_inline(&text, InlineRole::Code),
            Event::SoftBreak => self.push_inline(" ", InlineRole::Text),
            Event::HardBreak => self.push_inline("\n", InlineRole::Text),
            Event::Rule => self.push_block(Block::Rule),
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                self.push_inline(marker, InlineRole::Muted);
            }
            Event::FootnoteReference(label) => {
                self.push_inline(&format!("[^{label}]"), InlineRole::Text);
            }
            Event::InlineMath(math) => self.push_inline(&format!("${math}$"), InlineRole::Text),
            Event::DisplayMath(math) => {
                self.push_inline(&format!("$${math}$$"), InlineRole::Text);
            }
            Event::InlineHtml(html) => {
                let cleaned = strip_html_comments(&html);
                let cleaned = cleaned.trim();
                if !cleaned.is_empty() {
                    self.push_inline(cleaned, InlineRole::Text);
                }
            }
            Event::Html(html) => {
                if let Some(buffer) = self.html.as_mut() {
                    buffer.push_str(&html);
                } else {
                    let cleaned = strip_html_comments(&html);
                    let cleaned = cleaned.trim();
                    if !cleaned.is_empty() {
                        self.push_inline(cleaned, InlineRole::Text);
                    }
                }
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>, offset: usize) {
        let top_level = self.frames.is_empty();
        // Tight list items contain their text without a Paragraph tag, so any
        // pending inline run must become a paragraph before a nested block
        // starts.
        if matches!(
            tag,
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::CodeBlock(_)
                | Tag::List(_)
                | Tag::BlockQuote(_)
                | Tag::Table(_)
                | Tag::HtmlBlock
                | Tag::Item
                | Tag::FootnoteDefinition(_)
        ) {
            self.flush_implicit_paragraph();
        }
        if matches!(
            tag,
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::CodeBlock(_)
                | Tag::List(_)
                | Tag::BlockQuote(_)
                | Tag::Table(_)
                | Tag::HtmlBlock
                | Tag::FootnoteDefinition(_)
        ) && top_level
        {
            self.root_start = Some((offset, self.root.len()));
        }

        match tag {
            Tag::Paragraph => {
                if top_level {
                    self.inline.clear();
                    self.styles.clear();
                }
            }
            Tag::Heading { level, .. } => {
                self.heading = Some(level as u8);
                if top_level {
                    self.inline.clear();
                    self.styles.clear();
                }
            }
            Tag::BlockQuote(_) => self.frames.push(Frame::Quote { blocks: Vec::new() }),
            Tag::CodeBlock(kind) => {
                let lang = match &kind {
                    CodeBlockKind::Fenced(lang) => {
                        let lang = lang.trim();
                        if lang.is_empty() {
                            None
                        } else {
                            Some(lang.to_string())
                        }
                    }
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(CodeBuf {
                    lang,
                    text: String::new(),
                });
            }
            Tag::List(start) => self.frames.push(Frame::List {
                ordered: start.is_some(),
                start: start.unwrap_or(1),
                items: Vec::new(),
            }),
            Tag::Item => self.frames.push(Frame::Item { blocks: Vec::new() }),
            Tag::Table(aligns) => {
                self.table = Some(TableBuf {
                    aligns,
                    head_cells: Vec::new(),
                    head: Vec::new(),
                    row: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                });
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableCell => self.inline.clear(),
            Tag::Emphasis => self.styles.push(Modifier::ITALIC),
            Tag::Strong => self.styles.push(Modifier::BOLD),
            Tag::Strikethrough => self.styles.push(Modifier::CROSSED_OUT),
            Tag::Link { dest_url, .. } => self.links.push(LinkBuf {
                dest: dest_url.to_string(),
                text: String::new(),
            }),
            Tag::Image { dest_url, .. } => self.images.push(ImageBuf {
                dest: dest_url.to_string(),
                alt: String::new(),
            }),
            Tag::HtmlBlock => self.html = Some(String::new()),
            // Definition lists, footnotes and metadata blocks are not enabled;
            // if they ever appear, their blocks are rendered like normal ones.
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::MetadataBlock(_)
            | Tag::Superscript
            | Tag::Subscript => {}
        }
    }

    fn end(&mut self, tag: TagEnd, offset: usize) {
        match tag {
            TagEnd::Paragraph => {
                let inlines = std::mem::take(&mut self.inline);
                if !inlines.is_empty() {
                    self.push_block(Block::Paragraph(inlines));
                }
            }
            TagEnd::Heading(_) => {
                let inlines = std::mem::take(&mut self.inline);
                if let Some(level) = self.heading.take() {
                    self.push_block(Block::Heading { level, inlines });
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_implicit_paragraph();
                if let Some(Frame::Quote { blocks }) = self.frames.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    let mut lines: Vec<String> =
                        code.text.split('\n').map(str::to_string).collect();
                    while lines.last().is_some_and(String::is_empty) {
                        lines.pop();
                    }
                    // While streaming, a closing fence arrives one character at
                    // a time; showing "``" as code content makes the block
                    // flicker, so drop a partial fence line.
                    if lines.last().is_some_and(|line| is_partial_fence(line)) {
                        lines.pop();
                    }
                    self.push_block(Block::Code {
                        lang: code.lang,
                        lines,
                    });
                }
            }
            TagEnd::List(ordered) => {
                if let Some(Frame::List { start, items, .. }) = self.frames.pop() {
                    self.push_block(Block::List {
                        ordered,
                        start,
                        items,
                    });
                }
            }
            TagEnd::Item => {
                self.flush_implicit_paragraph();
                if let Some(Frame::Item { blocks }) = self.frames.pop() {
                    match self.frames.last_mut() {
                        Some(Frame::List { items, .. }) => items.push(blocks),
                        _ => {
                            for block in blocks {
                                self.push_block(block);
                            }
                        }
                    }
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.push_block(Block::Table {
                        aligns: table.aligns,
                        head: table.head,
                        rows: table.rows,
                    });
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = false;
                    table.head = std::mem::take(&mut table.head_cells);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.inline);
                if let Some(table) = self.table.as_mut() {
                    if table.in_head {
                        table.head_cells.push(cell);
                    } else {
                        table.row.push(cell);
                    }
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                if let Some(link) = self.links.pop() {
                    self.finish_link(link);
                }
            }
            TagEnd::Image => {
                if let Some(image) = self.images.pop() {
                    let alt = image.alt.trim();
                    let label = if alt.is_empty() {
                        image.dest
                    } else {
                        alt.to_string()
                    };
                    if !label.is_empty() {
                        self.push_inline(&format!("[图片: {label}]"), InlineRole::Muted);
                    }
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(html) = self.html.take() {
                    let cleaned = strip_html_comments(&html);
                    let cleaned = cleaned.trim();
                    if !cleaned.is_empty() {
                        self.push_block(Block::Paragraph(vec![Inline::text(cleaned)]));
                    }
                }
            }
            TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::MetadataBlock(_) => {}
        }

        // Close the span of a top-level block once its tag ends. A nested end
        // (e.g. a paragraph inside a quote) must not consume the outer span.
        if self.frames.is_empty()
            && matches!(
                tag,
                TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::CodeBlock
                    | TagEnd::List(_)
                    | TagEnd::BlockQuote(_)
                    | TagEnd::Table
                    | TagEnd::HtmlBlock
                    | TagEnd::FootnoteDefinition
            )
        {
            if let Some((start, len_before)) = self.root_start.take() {
                // An empty block (e.g. an HTML comment) pushes nothing, and the
                // span must not be attached to the previous block instead.
                if self.root.len() > len_before {
                    if let Some(last) = self.root.last_mut() {
                        last.span = start..offset;
                    }
                }
            }
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(code) = self.code.as_mut() {
            code.text.push_str(text);
            return;
        }
        if let Some(html) = self.html.as_mut() {
            html.push_str(text);
            return;
        }
        if let Some(image) = self.images.last_mut() {
            image.alt.push_str(text);
            return;
        }
        if let Some(link) = self.links.last_mut() {
            link.text.push_str(text);
        }
        self.push_inline(text, InlineRole::Text);
    }

    fn push_inline(&mut self, text: &str, role: InlineRole) {
        if text.is_empty() {
            return;
        }
        let role = if role == InlineRole::Text && !self.links.is_empty() {
            InlineRole::Link
        } else {
            role
        };
        let mut modifiers = Modifier::empty();
        for modifier in &self.styles {
            modifiers |= *modifier;
        }
        self.inline.push(Inline {
            text: text.to_string(),
            role,
            modifiers,
        });
    }

    /// Turn an unterminated inline run into a paragraph (tight list items).
    fn flush_implicit_paragraph(&mut self) {
        if self.inline.is_empty() || self.heading.is_some() || self.table.is_some() {
            return;
        }
        let inlines = std::mem::take(&mut self.inline);
        self.styles.clear();
        self.push_block(Block::Paragraph(inlines));
    }

    fn finish_link(&mut self, link: LinkBuf) {
        if link.dest.is_empty() || !self.images.is_empty() {
            return;
        }
        let without_scheme = link.dest.strip_prefix("mailto:").unwrap_or(&link.dest);
        if link.text != link.dest && link.text != without_scheme {
            self.push_inline(&format!(" ({})", link.dest), InlineRole::LinkUrl);
        }
    }

    fn push_block(&mut self, block: Block) {
        match self.frames.last_mut() {
            Some(Frame::Quote { blocks }) | Some(Frame::Item { blocks }) => blocks.push(block),
            Some(Frame::List { .. }) | None => self.root.push(SpannedBlock { block, span: 0..0 }),
        }
    }

    fn finish(mut self) -> Vec<SpannedBlock> {
        // The parser balances Start/End, so only a malformed event stream can
        // leave frames open; flush them as plain blocks instead of dropping
        // their content.
        while let Some(frame) = self.frames.pop() {
            match frame {
                Frame::Quote { blocks } => self.push_block(Block::Quote(blocks)),
                Frame::List {
                    ordered,
                    start,
                    items,
                } => self.push_block(Block::List {
                    ordered,
                    start,
                    items,
                }),
                Frame::Item { blocks } => {
                    for block in blocks {
                        self.push_block(block);
                    }
                }
            }
        }
        self.root
    }
}

/// A closing fence that has only partially arrived (` ``, `~`, ...).
fn is_partial_fence(line: &str) -> bool {
    let trimmed = line.trim();
    let length = trimmed.chars().count();
    length > 0
        && length < 3
        && (trimmed.chars().all(|ch| ch == '`') || trimmed.chars().all(|ch| ch == '~'))
}

/// Remove HTML comments, including an unterminated one at the end of a
/// streaming message.
fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some(start) = rest.find("<!--") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        match after.find("-->") {
            Some(end) => rest = &after[end + 3..],
            None => break,
        }
    }
    out
}
