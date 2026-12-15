//! Reflow tables when the terminal width changes. Layout sees only visible text, never ANSI bytes.
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const STRIKE: u8 = 4;
const ACCENT: u8 = 8;
const CODE: u8 = 16;
const INLINE: u8 = 64;
const UNDERLINE: u8 = 32;

#[derive(Default)]
pub struct Document {
    pub text: String,
    pub has_table: bool,
    spans: Vec<(Range<usize>, u8)>,
    pub images: Vec<Range<usize>>,
}

impl Document {
    fn push(&mut self, text: &str, style: u8) {
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(text);
        if style != 0 {
            self.spans.push((start..self.text.len(), style));
        }
    }

    fn append_slice(&mut self, cell: &Document, range: Range<usize>) {
        let offset = self.text.len();
        self.text.push_str(&cell.text[range.clone()]);
        let first = cell.spans.partition_point(|(s, _)| s.end <= range.start);
        for (s, style) in &cell.spans[first..] {
            if s.start >= range.end {
                break;
            }
            let start = offset + s.start.saturating_sub(range.start);
            let end = offset + (s.end.min(range.end) - range.start);
            self.spans.push((start..end, *style));
        }
    }

    fn newline(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }

    pub fn draw(&self, frame: &mut String, text: &str, offset: usize, base: &str) {
        let mut written = 0;
        let first = self.spans.partition_point(|(r, _)| r.end <= offset);
        for (range, style) in &self.spans[first..] {
            if range.start >= offset + text.len() {
                break;
            }
            let start = range.start.saturating_sub(offset);
            let end = (range.end - offset).min(text.len());
            frame.push_str(&text[written..start]);
            for (flag, ansi) in [
                (BOLD, "\x1b[1m"),
                (ITALIC, "\x1b[3m"),
                (STRIKE, "\x1b[9m"),
                (UNDERLINE, "\x1b[4m"),
                (ACCENT, "\x1b[38;2;218;177;137m"),
                (INLINE, "\x1b[1;48;2;103;69;47;38;2;255;231;186m"),
                (CODE, "\x1b[48;2;69;54;42;38;2;239;205;167m"),
            ] {
                if style & flag != 0 {
                    frame.push_str(ansi);
                }
            }
            frame.push_str(&text[start..end]);
            frame.push_str("\x1b[0m");
            frame.push_str(base);
            written = end;
        }
        frame.push_str(&text[written..]);
    }
}

struct Table {
    parent: Document,
    align: Vec<Alignment>,
    cells: Vec<Document>,
}

impl Table {
    fn finish(mut self, width: usize, limit: usize) -> Option<Document> {
        let out = &mut self.parent;
        out.has_table = true;
        let count = self.align.len();
        let mut widths = vec![1; count];
        for (i, cell) in self.cells.iter().enumerate() {
            let w = &mut widths[i % count];
            *w = (*w).max(cell.text.width());
        }

        // Cap the widest columns first, leaving short columns at natural width.
        let budget = width.saturating_sub(3 * (count - 1));
        let mut low = 0;
        let mut high = widths.iter().copied().max()?.min(width);
        while low < high {
            let cap = (low + high).div_ceil(2);
            if widths.iter().map(|w| cap.min(*w)).sum::<usize>() <= budget {
                low = cap;
            } else {
                high = cap - 1;
            }
        }
        let cap = low;
        // Keep image markers contiguous for hit testing. On very small screens
        // use one field per line and let the normal chat wrapper handle it.
        let stacked = cap < 4 && widths.iter().any(|&w| w > cap)
            || self
                .cells
                .iter()
                .any(|c| c.text.contains('\x01') && c.text.width() > cap);
        for w in &mut widths {
            *w = (*w).min(cap);
        }
        let divider = if stacked {
            "─".repeat(width.min(12))
        } else {
            widths
                .iter()
                .map(|w| "─".repeat(*w))
                .collect::<Vec<_>>()
                .join("─┼─")
        };
        for (row, cells) in self.cells.chunks(count).enumerate() {
            if row == 1 || stacked && row > 0 {
                out.push(&divider, ACCENT);
                out.newline();
            }
            if stacked {
                for (i, cell) in cells.iter().enumerate() {
                    out.push(&format!("{}. ", i + 1), ACCENT);
                    out.append_slice(cell, 0..cell.text.len());
                    out.newline();
                }
                continue;
            }
            let lines: Vec<_> = cells
                .iter()
                .zip(&widths)
                .map(|(cell, &w)| {
                    let mut starts = Vec::new();
                    crate::chat::wrap(&cell.text, w, |start| starts.push(start));
                    starts.push(cell.text.len());
                    starts
                })
                .collect();
            let height = lines.iter().map(|l| l.len() - 1).max().unwrap_or(0);
            for line in 0..height {
                if out.text.len() > limit {
                    return None;
                }
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        out.push(" │ ", ACCENT);
                    }
                    let range = lines[i].get(line..=line + 1).map_or(0..0, |s| s[0]..s[1]);
                    let free = widths[i].saturating_sub(cell.text[range.clone()].width());
                    let left = match self.align[i] {
                        Alignment::Right => free,
                        Alignment::Center => free / 2,
                        _ => 0,
                    };
                    out.text.extend(std::iter::repeat_n(' ', left));
                    out.append_slice(cell, range);
                    out.text.extend(std::iter::repeat_n(' ', free - left));
                }
                out.text.push('\n');
            }
        }
        Some(self.parent)
    }
}

pub fn parse<'a>(
    source: &str,
    width: usize,
    images: impl Iterator<Item = &'a Range<usize>>,
) -> Option<Document> {
    if !source.starts_with("    ")
        && !source.contains([
            '*', '_', '~', '#', '[', '\x60', '>', '-', '+', '|', '=', '.', ')', '&', '<', '\n',
        ])
    {
        return None;
    }
    // Protect actual attachments from Markdown link syntax. Cleaned input
    // cannot contain this control character. Keep byte lengths unchanged.
    let mut protected = String::new();
    let mut labels = Vec::new();
    let mut pos = 0;
    for range in images {
        protected.push_str(&source[pos..range.start]);
        protected.push('\x01');
        protected.push_str(&source[range.start + 1..range.end]);
        labels.push(&source[range.clone()]);
        pos = range.end;
    }
    let input = if labels.is_empty() {
        source
    } else {
        protected.push_str(&source[pos..]);
        &protected
    };
    let mut doc = Document::default();
    let mut style = 0;
    let mut stack = Vec::new();
    let mut lists = Vec::new();
    let mut links = Vec::new();
    let mut quotes = 0;
    let mut block = false;
    let mut table: Option<Table> = None;
    let limit = source.len().saturating_mul(32).max(8192);
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    for event in Parser::new_ext(input, opts) {
        // Bound expansion from repeated reference links and deep indentation.
        if doc.text.len() > limit {
            return None;
        }
        match event {
            Event::Start(tag) => {
                stack.push(style);
                match tag {
                    Tag::Heading { .. } => {
                        doc.newline();
                        style |= BOLD | ACCENT;
                    }
                    Tag::Paragraph => {
                        if block {
                            doc.newline();
                            doc.text.push('\n');
                        }
                        for _ in 0..quotes {
                            doc.push("│ ", ACCENT);
                        }
                    }
                    Tag::Strong => style |= BOLD,
                    Tag::Emphasis => style |= ITALIC,
                    Tag::Strikethrough => style |= STRIKE,
                    Tag::BlockQuote(_) => {
                        doc.newline();
                        quotes += 1;
                        style |= ITALIC;
                    }
                    Tag::CodeBlock(kind) => {
                        doc.newline();
                        if let CodeBlockKind::Fenced(lang) = kind
                            && let Some(name) = lang.split_whitespace().next()
                        {
                            doc.push(name, ACCENT);
                            doc.newline();
                        }
                        style |= CODE;
                    }
                    Tag::List(start) => lists.push(start),
                    Tag::Item => {
                        doc.newline();
                        for _ in 1..lists.len() {
                            doc.text.push_str("  ");
                        }
                        if let Some(Some(n)) = lists.last_mut() {
                            doc.push(&format!("{n}. "), ACCENT);
                            *n += 1;
                        } else {
                            doc.push("• ", ACCENT);
                        }
                    }
                    Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                        links.push((doc.text.len(), dest_url));
                        style |= UNDERLINE | ACCENT;
                    }
                    Tag::Table(align) => {
                        doc.newline();
                        table = Some(Table {
                            parent: std::mem::take(&mut doc),
                            align,
                            cells: Vec::new(),
                        });
                    }
                    Tag::TableHead => style |= BOLD | ACCENT,
                    _ => {}
                }
                block = false;
            }
            Event::End(tag) => {
                style = stack.pop().unwrap_or_default();
                match tag {
                    TagEnd::Link | TagEnd::Image => {
                        if let Some((start, url)) = links.pop()
                            && !url.is_empty()
                            && &doc.text[start..] != url.as_ref()
                        {
                            let has_label = start != doc.text.len();
                            if has_label {
                                doc.push(" (", style);
                            }
                            doc.push(&url, UNDERLINE | ACCENT);
                            if has_label {
                                doc.push(")", style);
                            }
                        }
                    }
                    TagEnd::List(_) => {
                        lists.pop();
                        doc.newline();
                    }
                    TagEnd::BlockQuote(_) => {
                        quotes -= 1;
                        doc.newline();
                    }
                    TagEnd::TableCell => table.as_mut()?.cells.push(std::mem::take(&mut doc)),
                    TagEnd::Table => {
                        doc = table.take()?.finish(width, limit)?;
                        block = true;
                    }
                    TagEnd::Heading(_) | TagEnd::CodeBlock => doc.newline(),
                    TagEnd::Paragraph => block = true,
                    _ => {}
                }
            }
            Event::Text(s) | Event::Html(s) | Event::InlineHtml(s) => doc.push(&s, style),
            Event::Code(s) => doc.push(&s, style | INLINE),
            Event::SoftBreak | Event::HardBreak => {
                doc.text.push('\n');
                for _ in 0..quotes {
                    doc.push("│ ", ACCENT);
                }
            }
            Event::TaskListMarker(done) => doc.push(if done { "[x] " } else { "[ ] " }, ACCENT),
            Event::Rule => {
                doc.newline();
                doc.push("────────", ACCENT);
                doc.newline();
            }
            _ => {}
        }
    }
    if doc.text.ends_with('\n') {
        doc.text.pop();
    }
    for (i, _) in doc.text.match_indices('\x01') {
        let label = labels.get(doc.images.len())?;
        if !doc.text[i + 1..].starts_with(&label[1..]) {
            return None;
        }
        doc.images.push(i..i + label.len());
    }
    if doc.images.len() != labels.len() {
        return None;
    }
    if !doc.images.is_empty() {
        doc.text = doc.text.replace('\x01', "[");
    }
    if doc.text.chars().any(|c| c.is_control() && c != '\n') || doc.text.is_empty() {
        return None;
    }
    if doc.spans.is_empty() {
        return None;
    }
    Some(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_and_inline_styles() {
        let doc = parse("# Judul\n\n> **tebal *miring***\n\n- [x] ~~lama~~\n- [baru](https://example.org)\n\n3. tiga",80,std::iter::empty()).unwrap();
        assert_eq!(
            doc.text,
            "Judul\n│ tebal miring\n• [x] lama\n• baru (https://example.org)\n3. tiga"
        );
        assert!(
            doc.spans
                .iter()
                .any(|(range, style)| &doc.text[range.clone()] == "miring"
                    && *style == BOLD | ITALIC)
        );
        assert!(doc.spans.iter().any(|(_, style)| *style == STRIKE));
    }

    #[test]
    fn wrapped_code_stays_literal_and_restores_background() {
        let doc = parse("```rust\n  **界abc**\n```\n\n`ok`", 80, std::iter::empty()).unwrap();
        assert_eq!(doc.text, "rust\n  **界abc**\nok");
        let mut frame = String::new();
        doc.draw(&mut frame, "abc", doc.text.find("abc").unwrap(), "base");
        assert!(frame.ends_with("abc\x1b[0mbase"));
    }

    #[test]
    fn columns_use_terminal_width_and_markdown_alignment() {
        let source = "Nama | Status | Jumlah\n:---|:---:|---:\n界 | **OK** | 2\n\nSelesai";
        let doc = parse(source, 40, std::iter::empty()).unwrap();
        assert_eq!(
            doc.text,
            "Nama │ Status │ Jumlah\n─────┼────────┼───────\n界   │   OK   │      2\n\nSelesai"
        );
        let narrow = parse(source, 10, std::iter::empty()).unwrap();
        assert!(narrow.text.contains("1. 界\n2. OK\n3. 2"));
    }

    #[test]
    fn wrapped_table_preserves_inline_style_and_attachment_offsets() {
        let source = "Code | File\n---|---\n`abcdefghijk` | [#image 1]";
        let start = source.find('[').unwrap();
        let label = start..source.len();
        let doc = parse(source, 23, std::iter::once(&label)).unwrap();
        assert!(doc.text.lines().all(|line| line.width() == 23));
        assert_eq!(&doc.text[doc.images[0].clone()], "[#image 1]");
        let segments: Vec<_> = doc
            .spans
            .iter()
            .filter(|(_, style)| *style == INLINE)
            .map(|(s, _)| &doc.text[s.clone()])
            .collect();
        assert_eq!(segments, ["abcdefghij", "k"]);
        let mut frame = String::new();
        doc.draw(&mut frame, "k", doc.text.rfind('k').unwrap(), "base");
        assert!(frame.contains("\x1b[1;48;2;103;69;47;38;2;255;231;186mk\x1b[0mbase"));
    }

    #[test]
    fn tables_and_control_entities() {
        let doc = parse("A | B\n---|---\na | b", 80, std::iter::empty()).unwrap();
        assert_eq!(doc.text, "A │ B\n──┼──\na │ b");
        assert!(
            parse("**&#27;[2J**", 80, std::iter::empty())
                .is_none_or(|doc| !doc.text.contains('\x1b'))
        );
    }
}
