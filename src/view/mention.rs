//! Inline `@` mention picker drawn directly above the composer.
//!
//! The panel keeps the left rail used by the other pickers (`╭─`, `│ `, `╰─`)
//! and spends its width on hierarchy: the header names the picker and the
//! folder or workspace context, rows dim the parent path and emphasize the
//! basename, and matched characters are underlined in the accent color.

use super::*;
use crate::chat::mention::Mention;
use nexi_file_index::{CandidateKind, MatchSpan, SearchResult};

const FOCUS: &str = "\x1b[22;1;33m";
const MATCH: &str = "\x1b[22;4;33m";
const DIR: &str = "\x1b[22;36m";
const DIR_SEL: &str = "\x1b[22;1;36m";
const FILE: &str = "\x1b[22;39m";
const FILE_SEL: &str = "\x1b[22;1;39m";
const PARENT: &str = "\x1b[22;39;2m";
const ERROR: &str = "\x1b[22;31m";

const HINTS: [&str; 5] = [
    "↑↓ move  Tab/Enter insert  Esc close",
    "↑↓ move  Enter insert  Esc",
    "↑↓ Enter Esc",
    "Enter Esc",
    "Esc",
];

/// Height the panel wants, within the rows left above the composer. Keeps at
/// least one history row visible and never takes more than a third of the
/// screen for its list.
pub(super) fn height(mention: &Mention, available: usize, terminal_rows: usize) -> usize {
    if !mention.is_open() || available == 0 {
        return 0;
    }
    let budget = available.saturating_sub(1);
    if budget == 0 {
        return 0;
    }
    let max_items = (terminal_rows / 3).clamp(2, 8);
    let wanted = mention.rows().len().clamp(1, max_items);
    (wanted + 2).min(budget)
}

fn chrome(height: usize) -> (bool, bool) {
    if height >= 3 {
        (true, true)
    } else if height == 2 {
        (true, false)
    } else {
        (false, false)
    }
}

fn clear_row(frame: &mut String, row: usize) {
    write!(frame, "\x1b[{row};1H{RESET}\x1b[K").unwrap();
}

fn rail(frame: &mut String, row: usize, edge: &str) {
    clear_row(frame, row);
    write!(frame, " {MUTED}{edge}{RESET}").unwrap();
}

pub(super) fn draw(
    frame: &mut String,
    mention: &Mention,
    top: usize,
    height: usize,
    cols: usize,
) -> usize {
    let (header, footer) = chrome(height);
    let items = height.saturating_sub(usize::from(header) + usize::from(footer));
    let content = cols.saturating_sub(4);
    let path_width = cols.saturating_sub(6);
    let rows = mention.rows();
    let count = rows.len();
    let selected = mention.selected().min(count.saturating_sub(1));
    let mut row = top;
    if header {
        draw_header(frame, row, mention, count, selected, content);
        row += 1;
    }
    let first = if count == 0 {
        0
    } else {
        selected
            .saturating_sub(items / 2)
            .min(count.saturating_sub(items))
    };
    for index in 0..items {
        let screen_row = row + index;
        match rows.get(first + index) {
            Some(result) => draw_item(
                frame,
                screen_row,
                result,
                first + index == selected,
                path_width,
            ),
            None if index == 0 => draw_placeholder(frame, screen_row, mention, path_width),
            None => clear_row(frame, screen_row),
        }
    }
    row += items;
    if footer {
        draw_footer(frame, row, mention, content);
    }
    height
}

fn draw_header(
    frame: &mut String,
    row: usize,
    mention: &Mention,
    count: usize,
    selected: usize,
    content: usize,
) {
    rail(frame, row, "╭─");
    if content == 0 {
        frame.push_str(RESET);
        return;
    }
    let counter = format!(" {}/{}", (selected + 1).min(count), count);
    let note = mention.progress_note();
    let right_width = counter.width() + note.as_ref().map_or(0, |note| note.width() + 1);
    if content < 16 || right_width + 4 >= content {
        let text = format!(" @ {counter} ");
        write!(
            frame,
            "{FOCUS}{}{RESET}",
            crate::wizard::fit(&text, content)
        )
        .unwrap();
        return;
    }
    let context = compact(
        &clean(&mention.context_label()).replace('\n', " "),
        content.saturating_sub(right_width + 6),
    );
    let title_long = " @ Files ";
    let title_short = " @ ";
    let mut used = 0usize;
    let mut title = "";
    if title_long.width() <= content - right_width - 3 {
        title = title_long;
        used += title.width();
    } else if title_short.width() <= content - right_width - 2 {
        title = title_short;
        used += title.width();
    }
    write!(frame, "{FOCUS}{title}{RESET}").unwrap();
    let mut context_part = String::new();
    if !context.is_empty() {
        let remaining = content.saturating_sub(used + right_width);
        if remaining >= context.width() + 3 {
            context_part = format!(" {context} ");
        }
    }
    if !context_part.is_empty() {
        write!(frame, "{MUTED}{context_part}{RESET}").unwrap();
    }
    let used = used + context_part.width() + right_width;
    let rule = content.saturating_sub(used);
    if rule > 0 {
        write!(frame, "{MUTED}{}{RESET}", "─".repeat(rule)).unwrap();
    }
    if let Some(note) = note {
        write!(frame, "{MUTED}{note} {RESET}").unwrap();
    }
    write!(frame, "{FOCUS}{counter}{RESET}").unwrap();
}

fn draw_placeholder(frame: &mut String, row: usize, mention: &Mention, width: usize) {
    rail(frame, row, "│ ");
    let message = if mention.pending() {
        "Listing folder…"
    } else if !mention.error().is_empty() {
        "No matches"
    } else if mention.index_loading() {
        "Indexing workspace…"
    } else {
        "No matching files"
    };
    write!(frame, "  {MUTED}{}{RESET}", compact(message, width)).unwrap();
}

fn draw_footer(frame: &mut String, row: usize, mention: &Mention, content: usize) {
    rail(frame, row, "╰─");
    if !mention.error().is_empty() {
        let error = compact(
            &clean(mention.error()).replace('\n', " "),
            content.saturating_sub(1),
        );
        write!(frame, " {ERROR}{error}{RESET}").unwrap();
        return;
    }
    let hint = HINTS
        .iter()
        .find(|hint| hint.width() + 2 <= content)
        .copied()
        .unwrap_or("");
    write!(frame, " {MUTED}{hint}{RESET}").unwrap();
}

fn draw_item(frame: &mut String, row: usize, result: &SearchResult, selected: bool, width: usize) {
    rail(frame, row, "│ ");
    let (marker, style) = if selected {
        ("› ", FOCUS)
    } else {
        ("  ", MUTED)
    };
    write!(frame, "{style}{marker}{RESET}").unwrap();
    write_path(frame, result, selected, width);
    frame.push_str(RESET);
}

fn write_path(frame: &mut String, result: &SearchResult, selected: bool, width: usize) {
    if width == 0 {
        return;
    }
    let is_dir = result.kind == CandidateKind::Directory;
    let path = result.path.as_str();
    let base_start = path.rfind('/').map_or(0, |index| index + 1);
    let parent = &path[..base_start];
    let basename = &path[base_start..];
    let name_style = match (is_dir, selected) {
        (true, true) => DIR_SEL,
        (true, false) => DIR,
        (false, true) => FILE_SEL,
        (false, false) => FILE,
    };
    let slash = if is_dir { "/" } else { "" };
    let name_width = basename.width() + usize::from(is_dir);
    if name_width > width {
        let display = format!("{basename}{slash}");
        write!(frame, "{name_style}{}{RESET}", compact(&display, width)).unwrap();
        return;
    }
    let remaining = width - name_width;
    let mut parent_start = 0usize;
    let mut ellipsis = false;
    if parent.width() > remaining {
        if remaining >= 2 {
            let kept = suffix(parent, remaining - 1);
            parent_start = base_start - kept.len();
            ellipsis = true;
        } else {
            parent_start = base_start;
        }
    }
    if parent_start < base_start {
        if ellipsis {
            write!(frame, "{PARENT}…").unwrap();
        }
        write_spans(
            frame,
            &path[parent_start..base_start],
            parent_start,
            PARENT,
            &result.matched_spans,
        );
    }
    write_spans(
        frame,
        basename,
        base_start,
        name_style,
        &result.matched_spans,
    );
    if is_dir {
        write!(frame, "{name_style}/{RESET}").unwrap();
    }
}

fn write_spans(
    frame: &mut String,
    text: &str,
    original_start: usize,
    base_style: &str,
    spans: &[MatchSpan],
) {
    if text.is_empty() {
        return;
    }
    let start = original_start;
    let end = original_start + text.len();
    let mut ranges: Vec<(usize, usize)> = spans
        .iter()
        .filter_map(|span| {
            let span_start = usize::from(span.byte_start).max(start);
            let span_end = usize::from(span.byte_end).min(end);
            (span_start < span_end).then_some((span_start, span_end))
        })
        .collect();
    ranges.sort_unstable();
    let mut cursor = start;
    for (span_start, span_end) in ranges {
        if span_start < cursor {
            continue;
        }
        if span_start > cursor {
            write!(
                frame,
                "{base_style}{}",
                &text[cursor - start..span_start - start]
            )
            .unwrap();
        }
        write!(
            frame,
            "{MATCH}{}",
            &text[span_start - start..span_end - start]
        )
        .unwrap();
        cursor = span_end;
    }
    if cursor < end {
        write!(frame, "{base_style}{}", &text[cursor - start..end - start]).unwrap();
    }
    frame.push_str(RESET);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn result(path: &str, kind: CandidateKind, spans: &[(u16, u16)]) -> SearchResult {
        SearchResult {
            path: path.to_owned(),
            kind,
            matched_spans: spans
                .iter()
                .map(|&(byte_start, byte_end)| MatchSpan {
                    byte_start,
                    byte_end,
                })
                .collect(),
        }
    }

    #[test]
    fn path_rows_show_parent_muted_basename_colored_and_matches_underlined() {
        let item = result("src/widgets/button.rs", CandidateKind::File, &[(12, 16)]);
        let mut frame = String::new();
        write_path(&mut frame, &item, false, 40);
        let plain = crate::team::strip_ansi(&frame);
        assert_eq!(plain, "src/widgets/button.rs");
        assert!(frame.contains(PARENT));
        assert!(frame.contains(FILE));
        assert!(frame.contains(&format!("{MATCH}butt")), "{frame:?}");

        let widget = result("src/widgets", CandidateKind::Directory, &[]);
        let mut frame = String::new();
        write_path(&mut frame, &widget, true, 40);
        let plain = crate::team::strip_ansi(&frame);
        assert_eq!(plain, "src/widgets/");
        assert!(frame.contains(DIR_SEL));
    }

    #[test]
    fn long_paths_keep_the_basename_and_fit_the_budget() {
        let long = result(
            "very/long/parent/folder/somewhere/button.rs",
            CandidateKind::File,
            &[],
        );
        let mut frame = String::new();
        write_path(&mut frame, &long, false, 20);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.ends_with("button.rs"), "{plain}");
        assert!(plain.starts_with('…'), "{plain}");
        assert!(plain.width() <= 20, "{plain}");

        let wide = result("src/a-really-long-file-name.rs", CandidateKind::File, &[]);
        let mut frame = String::new();
        write_path(&mut frame, &wide, false, 10);
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.width() <= 10 && plain.starts_with('…'), "{plain}");
    }

    fn wait_for(chat: &mut Chat, condition: impl Fn(&Chat) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            chat.tick();
            if condition(chat) {
                return;
            }
            assert!(Instant::now() < deadline, "mention rows did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_panel_renders_above_the_composer_and_keeps_history_visible() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        let mut chat = Chat::default();
        chat.attach_mention_workspace(dir.path(), None);
        let mut renderer = Renderer::default();
        chat.input(b"@src/");
        wait_for(&mut chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending() && chat.mention.rows().len() >= 2
        });
        let frame = renderer.render(&mut chat, (80, 24)).to_owned();
        assert!(renderer.mention_height > 0);
        let panel_top = renderer.viewport.height + 1;
        assert!(
            panel_top + renderer.mention_height <= chat.composer.area.start,
            "panel must sit above the composer"
        );
        assert!(frame.contains(&format!("\x1b[{panel_top};1H")), "{frame:?}");
        let plain = crate::team::strip_ansi(&frame);
        assert!(plain.contains("@ Files"), "{plain:?}");
        assert!(plain.contains("src/main.rs"), "{plain:?}");
        assert!(plain.contains("↑↓ move"), "{plain:?}");

        // Changing the selection repaints even though the draft is unchanged.
        chat.input(b"\x1b[A");
        let moved = renderer.render(&mut chat, (80, 24)).to_owned();
        assert_ne!(frame, moved);

        for cols in [8, 12, 20, 40, 80] {
            for rows in [4, 8, 12, 24, 40] {
                let resized = renderer.render(&mut chat, (cols, rows)).to_owned();
                assert!(resized.is_empty() || resized.starts_with('\x1b'));
                assert!(renderer.mention_height < rows);
                assert!(chat.composer.area.start < rows);
            }
        }
    }
}
