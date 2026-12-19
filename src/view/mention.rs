//! Inline `@` mention picker drawn directly above the composer.
//!
//! The panel keeps the left rail used by the other pickers (`╭─`, `│ `, `╰─`)
//! and spends its width on hierarchy: the header names the picker and the
//! folder or workspace context, rows dim the parent path and emphasize the
//! basename, and matched characters are underlined in the accent color.

use super::*;
use crate::chat::mention::{Mention, PanelView};
use nexi_file_index::{CandidateKind, MatchSpan, SearchResult};

const FOCUS: &str = "\x1b[22;1;33m";
const MATCH: &str = "\x1b[22;4;33m";
const DIR: &str = "\x1b[22;36m";
const DIR_SEL: &str = "\x1b[22;1;36m";
const FILE: &str = "\x1b[22;39m";
const FILE_SEL: &str = "\x1b[22;1;39m";
const PARENT: &str = "\x1b[22;39;2m";
const ERROR: &str = "\x1b[22;31m";
// Held-button feedback: the row under the pointer becomes a solid bar.
const PRESSED: &str = "\x1b[22;24;7m";
const PRESSED_NAME: &str = "\x1b[22;24;1;7m";
const PRESSED_MATCH: &str = "\x1b[22;24;1;4;7m";

#[derive(Clone, Copy)]
struct Palette {
    parent: &'static str,
    file: &'static str,
    file_selected: &'static str,
    dir: &'static str,
    dir_selected: &'static str,
    matched: &'static str,
    reset: &'static str,
}

const NORMAL: Palette = Palette {
    parent: PARENT,
    file: FILE,
    file_selected: FILE_SEL,
    dir: DIR,
    dir_selected: DIR_SEL,
    matched: MATCH,
    reset: RESET,
};

const PRESSED_PALETTE: Palette = Palette {
    parent: PRESSED,
    file: PRESSED_NAME,
    file_selected: PRESSED_NAME,
    dir: PRESSED_NAME,
    dir_selected: PRESSED_NAME,
    matched: PRESSED_MATCH,
    reset: "",
};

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
) -> PanelView {
    let (header, footer) = chrome(height);
    let items = height.saturating_sub(usize::from(header) + usize::from(footer));
    let content = cols.saturating_sub(4);
    let path_width = cols.saturating_sub(6);
    let rows = mention.rows();
    let count = rows.len();
    let selected = mention.selected().min(count.saturating_sub(1));
    let pressed = mention.pressed();
    let mut row = top;
    if header {
        draw_header(frame, row, mention, count, selected, content);
        row += 1;
    }
    let items_top = row;
    let first = if count == 0 {
        0
    } else {
        selected
            .saturating_sub(items / 2)
            .min(count.saturating_sub(items))
    };
    for index in 0..items {
        let screen_row = row + index;
        let row_index = first + index;
        match rows.get(row_index) {
            Some(result) => draw_item(
                frame,
                screen_row,
                result,
                row_index == selected,
                pressed == Some(row_index),
                path_width,
                cols,
            ),
            None if index == 0 => draw_placeholder(frame, screen_row, mention, path_width),
            None => clear_row(frame, screen_row),
        }
    }
    row += items;
    if footer {
        draw_footer(frame, row, mention, content);
    }
    PanelView {
        top: top.saturating_sub(1),
        height,
        items_top: items_top.saturating_sub(1),
        items,
        first,
        count,
        cols,
    }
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

fn draw_item(
    frame: &mut String,
    row: usize,
    result: &SearchResult,
    selected: bool,
    pressed: bool,
    width: usize,
    cols: usize,
) {
    if pressed {
        clear_row(frame, row);
        write!(frame, " {PRESSED}│ {PRESSED_NAME}› ").unwrap();
        let rendered = write_path_with(frame, result, selected, width, &PRESSED_PALETTE);
        // Pad with reverse-video spaces instead of relying on erase-to-eol:
        // terminals disagree on the background used by EL with SGR 7.
        let fill = cols.saturating_sub(5 + rendered);
        write!(frame, "{PRESSED}{}", " ".repeat(fill)).unwrap();
        frame.push_str(RESET);
        return;
    }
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
    let _ = write_path_with(frame, result, selected, width, &NORMAL);
}

/// Writes the styled path and returns the number of cells it occupies.
fn write_path_with(
    frame: &mut String,
    result: &SearchResult,
    selected: bool,
    width: usize,
    palette: &Palette,
) -> usize {
    if width == 0 {
        return 0;
    }
    let is_dir = result.kind == CandidateKind::Directory;
    let path = result.path.as_str();
    let base_start = path.rfind('/').map_or(0, |index| index + 1);
    let parent = &path[..base_start];
    let basename = &path[base_start..];
    let name_style = match (is_dir, selected) {
        (true, true) => palette.dir_selected,
        (true, false) => palette.dir,
        (false, true) => palette.file_selected,
        (false, false) => palette.file,
    };
    let reset = palette.reset;
    let slash = if is_dir { "/" } else { "" };
    let name_width = basename.width() + usize::from(is_dir);
    if name_width > width {
        let display = compact(&format!("{basename}{slash}"), width);
        let rendered = display.width();
        write!(frame, "{name_style}{display}{reset}").unwrap();
        return rendered;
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
            write!(frame, "{}…", palette.parent).unwrap();
        }
        write_spans(
            frame,
            &path[parent_start..base_start],
            parent_start,
            palette.parent,
            &result.matched_spans,
            palette,
        );
    }
    write_spans(
        frame,
        basename,
        base_start,
        name_style,
        &result.matched_spans,
        palette,
    );
    if is_dir {
        write!(frame, "{name_style}/{reset}").unwrap();
    }
    let parent_width = if parent_start < base_start {
        path[parent_start..base_start].width() + usize::from(ellipsis)
    } else {
        0
    };
    parent_width + name_width
}

fn write_spans(
    frame: &mut String,
    text: &str,
    original_start: usize,
    base_style: &str,
    spans: &[MatchSpan],
    palette: &Palette,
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
            "{}{}",
            palette.matched,
            &text[span_start - start..span_end - start]
        )
        .unwrap();
        cursor = span_end;
    }
    if cursor < end {
        write!(frame, "{base_style}{}", &text[cursor - start..end - start]).unwrap();
    }
    frame.push_str(palette.reset);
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
    fn press(col: usize, row: usize) -> String {
        format!("\x1b[<0;{col};{}M", row + 1)
    }

    fn release(col: usize, row: usize) -> String {
        format!("\x1b[<0;{col};{}m", row + 1)
    }

    /// Row index and zero-based chat-area screen row of the named candidate.
    fn screen_row(chat: &Chat, path: &str) -> (usize, usize) {
        let index = chat
            .mention
            .rows()
            .iter()
            .position(|row| row.path == path)
            .expect("candidate row");
        let view = chat.mention.panel_view().expect("panel geometry");
        assert!(
            index >= view.first && index < view.first + view.items,
            "row {index} is not drawn"
        );
        (index, view.items_top + (index - view.first))
    }

    fn workspace_with(names: &[&str]) -> (tempfile::TempDir, Chat) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for name in names {
            std::fs::write(dir.path().join("src").join(name), "").unwrap();
        }
        let mut chat = Chat::default();
        chat.attach_mention_workspace(dir.path(), None);
        (dir, chat)
    }

    fn open_src(chat: &mut Chat, count: usize) {
        chat.input(b"@src/");
        wait_for(chat, |chat| {
            chat.mention.is_open() && !chat.mention.pending() && chat.mention.rows().len() == count
        });
    }

    #[test]
    fn pointer_presses_for_feedback_and_selects_on_release() {
        let (_dir, mut chat) = workspace_with(&["alpha.rs", "beta.rs", "gamma.rs"]);
        let mut renderer = Renderer::default();
        open_src(&mut chat, 4);
        renderer.render(&mut chat, (80, 24));
        let initial = chat.mention.selected();
        let target = (0..chat.mention.rows().len())
            .find(|&index| {
                index != initial && chat.mention.rows()[index].kind == CandidateKind::File
            })
            .expect("another file row");
        let path = chat.mention.rows()[target].path.clone();
        let (_, row) = screen_row(&chat, &path);

        chat.input(press(8, row).as_bytes());
        assert!(chat.mention.is_open());
        assert_eq!(chat.mention.selected(), initial, "press must not select");
        assert_eq!(chat.draft, "@src/");
        assert_eq!(chat.mention.pressed(), Some(target));
        let held = renderer.render(&mut chat, (80, 24)).to_owned();
        assert!(held.contains(PRESSED), "held row needs click feedback");
        assert!(
            crate::team::strip_ansi(&held).contains(&format!("› {path}")),
            "the held row keeps its marker: {held:?}"
        );

        chat.input(release(8, row).as_bytes());
        assert_eq!(chat.mention.pressed(), None);
        assert_eq!(chat.draft, format!("@{path} "));
        assert_eq!(chat.cursor, chat.draft.len());
        assert!(!chat.mention.is_open());
    }

    #[test]
    fn pointer_drag_away_cancels_the_press_and_clears_feedback() {
        let (_dir, mut chat) = workspace_with(&["alpha.rs", "beta.rs", "gamma.rs"]);
        let mut renderer = Renderer::default();
        open_src(&mut chat, 4);
        renderer.render(&mut chat, (80, 24));
        let initial = chat.mention.selected();
        let target = (0..chat.mention.rows().len())
            .find(|&index| index != initial)
            .expect("another row");
        let path = chat.mention.rows()[target].path.clone();
        let (_, row) = screen_row(&chat, &path);
        let other = (0..chat.mention.rows().len())
            .find(|&index| index != target)
            .expect("another row");
        let other_path = chat.mention.rows()[other].path.clone();
        let (_, other) = screen_row(&chat, &other_path);

        chat.input(press(8, row).as_bytes());
        let held = renderer.render(&mut chat, (80, 24)).to_owned();
        assert!(held.contains(PRESSED));

        // Releasing on another row must not select that row either.
        chat.input(release(8, other).as_bytes());
        assert_eq!(chat.mention.pressed(), None);
        assert_eq!(chat.mention.selected(), initial);
        assert_eq!(chat.draft, "@src/");
        assert!(chat.mention.is_open());
        let cleared = renderer.render(&mut chat, (80, 24)).to_owned();
        assert!(!cleared.contains(PRESSED), "feedback must clear");

        // A drag keeps the press alive until the button is released.
        chat.input(press(8, row).as_bytes());
        let drag = format!("\x1b[<32;8;{}M", other + 1);
        chat.input(drag.as_bytes());
        assert_eq!(chat.mention.pressed(), Some(target));
        chat.input(release(8, other).as_bytes());
        assert_eq!(chat.mention.pressed(), None);
        assert_eq!(chat.mention.selected(), initial);
        assert_eq!(chat.draft, "@src/");
    }

    #[test]
    fn pointer_release_on_a_directory_drills_into_it() {
        let (dir, mut chat) = workspace_with(&["main.rs"]);
        std::fs::create_dir_all(dir.path().join("src/widgets")).unwrap();
        std::fs::write(dir.path().join("src/widgets/button.rs"), "").unwrap();
        let mut renderer = Renderer::default();
        open_src(&mut chat, 3);
        renderer.render(&mut chat, (80, 24));
        let (_, row) = screen_row(&chat, "src/widgets");

        chat.input(press(8, row).as_bytes());
        assert_eq!(chat.draft, "@src/", "press alone must not drill in");
        chat.input(release(8, row).as_bytes());
        assert_eq!(chat.draft, "@src/widgets/");
        assert_eq!(chat.cursor, chat.draft.len());
        wait_for(&mut chat, |chat| {
            chat.mention.is_open()
                && !chat.mention.pending()
                && chat
                    .mention
                    .rows()
                    .iter()
                    .any(|row| row.path == "src/widgets/button.rs")
        });
    }

    #[test]
    fn pointer_rows_follow_the_workspace_header_offset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "").unwrap();
        let mut chat = Chat::default();
        chat.attach_mention_workspace(dir.path(), None);
        chat.workspace = Some(crate::chat::workspace::Workspace::new(
            dir.path().to_owned(),
        ));
        let mut renderer = Renderer::default();
        open_src(&mut chat, 3);
        renderer.render(&mut chat, (80, 24));
        let header = chat.workspace.as_ref().unwrap().layout.header;
        assert_eq!(header, 1, "workspace header occupies the first row");
        let initial = chat.mention.selected();
        let target = (0..chat.mention.rows().len())
            .find(|&index| index != initial && index != 0)
            .expect("file row");
        let path = chat.mention.rows()[target].path.clone();
        let (_, row) = screen_row(&chat, &path);
        let raw = row + header;

        chat.input(press(8, raw).as_bytes());
        assert!(chat.mention.pressed().is_some(), "raw click row translated");
        chat.input(release(8, raw).as_bytes());
        assert_eq!(chat.draft, format!("@{path} "));
        assert!(!chat.mention.is_open());
    }
}
