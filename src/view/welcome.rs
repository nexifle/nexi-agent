use super::{RESET, SECONDARY, STRONG, VALUE};
use std::fmt::Write;
use unicode_width::UnicodeWidthStr;

const TITLE: &str = "Nexi Agent";
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const MARK: [&str; 2] = ["██▄ █", "█ ▀██"];
const MARK_WIDTH: usize = 5;
const MARK_GAP: usize = 2;
const SHORTCUTS: [(&str, &str); 4] = [
    ("/", "commands"),
    ("Ctrl+X", "workspace"),
    ("Ctrl+J", "newline"),
    ("Esc", "stop"),
];
const TIPS: [(&str, &str); 5] = [
    (
        "Ask Nexi to explore your codebase, implement features, or review changes.",
        "Explore code, build features, or review.",
    ),
    (
        "Use /resume to find and continue a session in this directory.",
        "Use /resume to continue a session.",
    ),
    (
        "Send a follow-up while Nexi is working to steer the current turn.",
        "Send a follow-up to steer the turn.",
    ),
    (
        "Open Workspace to see changed files and inspect their diffs.",
        "Inspect changed files in Workspace.",
    ),
    (
        "Use /models to choose a model for your next message.",
        "Choose a model with /models.",
    ),
];
pub(super) const TIP_COUNT: usize = TIPS.len();

pub(super) fn draw(
    frame: &mut String,
    width: usize,
    height: usize,
    gutter: usize,
    tip_index: usize,
    accent: &str,
) -> usize {
    let usable = width.saturating_sub(gutter.saturating_mul(2));
    if height == 0 || usable < TITLE.len() {
        return 0;
    }

    let top = if height >= 5 { 2 } else { 1 };
    let col = gutter + 1;
    let has_mark = height > top && usable >= MARK_WIDTH + MARK_GAP + TITLE.len();
    let text_offset = if has_mark { MARK_WIDTH + MARK_GAP } else { 0 };
    let text_width = usable - text_offset;
    let text_col = col + text_offset;
    if has_mark {
        let mark_style = if accent.is_empty() { STRONG } else { accent };
        for (index, row) in MARK.iter().enumerate() {
            write!(frame, "\x1b[{};{col}H{mark_style}{row}{RESET}", top + index).unwrap();
        }
    }

    write!(frame, "\x1b[{top};{text_col}H{STRONG}{TITLE}").unwrap();
    if text_width >= TITLE.len() + 2 + VERSION.len() {
        write!(frame, "{SECONDARY}  {VERSION}").unwrap();
    }
    frame.push_str(RESET);

    let mut occupied = top;
    let shortcuts_row = top + 1;
    if height >= shortcuts_row {
        let mut used = 0;
        for (key, label) in SHORTCUTS {
            let separator = if used == 0 { "" } else { " · " };
            let cells = separator.width() + key.len() + 1 + label.len();
            if used + cells > text_width {
                break;
            }
            if used == 0 {
                write!(frame, "\x1b[{shortcuts_row};{text_col}H").unwrap();
            }
            write!(
                frame,
                "{SECONDARY}{separator}{VALUE}{key}{SECONDARY} {label}"
            )
            .unwrap();
            used += cells;
        }
        if used > 0 {
            frame.push_str(RESET);
            occupied = shortcuts_row;
        }
    }

    let tip_row = top + 3;
    let (long, short) = TIPS[tip_index % TIP_COUNT];
    if height >= tip_row && short.len() <= usable {
        let tip = if long.len() <= usable { long } else { short };
        write!(frame, "\x1b[{tip_row};{col}H{SECONDARY}{tip}{RESET}").unwrap();
        occupied = tip_row;
    }
    occupied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::strip_ansi;

    #[test]
    fn full_banner_fits_with_the_tip_at_the_chat_gutter() {
        let mut frame = String::new();
        assert_eq!(draw(&mut frame, 90, 10, 2, 0, "\x1b[33m"), 5);
        assert!(frame.contains("\x1b[2;3H\x1b[33m██▄ █"));
        assert!(frame.contains("\x1b[3;3H\x1b[33m█ ▀██"));
        assert!(frame.contains("\x1b[2;10H"));
        assert!(frame.contains(&format!("\x1b[5;3H{SECONDARY}{}", TIPS[0].0)));
        let text = strip_ansi(&frame);
        assert!(text.contains(&format!("{TITLE}  {VERSION}")));
        assert!(text.contains("/ commands · Ctrl+X workspace · Ctrl+J newline · Esc stop"));
        assert_eq!(MARK[0].width(), MARK_WIDTH);
        assert_eq!(MARK[1].width(), MARK_WIDTH);
    }

    #[test]
    fn constrained_banner_omits_whole_elements() {
        let mut frame = String::new();
        assert_eq!(draw(&mut frame, 12, 1, 0, 0, ""), 1);
        assert_eq!(strip_ansi(&frame), TITLE);
        frame.clear();
        assert_eq!(draw(&mut frame, 26, 3, 2, 0, ""), 2);
        let text = strip_ansi(&frame);
        assert!(text.contains("/ commands"));
        assert!(!text.contains("Ctrl+X"));
        assert!(!text.contains(VERSION));
        assert!(!text.contains(TIPS[0].1));
        assert!(frame.contains(&format!("{STRONG}{}", MARK[0])));
        frame.clear();
        assert_eq!(draw(&mut frame, 50, 4, 2, 0, ""), 4);
        assert!(strip_ansi(&frame).ends_with(TIPS[0].1));
        frame.clear();
        assert_eq!(draw(&mut frame, 13, 5, 2, 0, ""), 0);
        assert!(frame.is_empty());
    }

    #[test]
    fn tip_selection_rotates_and_wraps() {
        for index in 0..=TIPS.len() {
            let mut frame = String::new();
            draw(&mut frame, 90, 10, 2, index, "");
            let displayed = &strip_ansi(&frame);
            assert!(displayed.ends_with(TIPS[index % TIPS.len()].0));
            assert!(!displayed.contains(TIPS[(index + 1) % TIPS.len()].0));
        }
    }
}
