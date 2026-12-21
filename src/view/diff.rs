//! Shared formatting for inline edit previews and the scrollable inspector.
use super::*;

const LIMIT: usize = 3;

fn changes(diff: &str) -> impl Iterator<Item = &str> {
    // Only the first two lines are file headers. A deletion can itself start with ---.
    diff.lines().skip(2).filter(|s| s.starts_with(['+', '-']))
}

pub(super) fn preview_height(diff: &str) -> usize {
    changes(diff).take(LIMIT + 1).count().max(1)
}

pub(super) fn preview(
    frame: &mut String,
    diff: &str,
    row: usize,
    width: usize,
    style: shimmer::ShimmerStyle,
) {
    if row == LIMIT {
        write!(frame, "{MUTED}{}{RESET}", prefix("… more changes", width)).unwrap();
    } else if let Some(line) = changes(diff).nth(row) {
        let safe = clean(&crate::team::strip_ansi(line));
        draw(frame, &safe, line.starts_with('+'), width, style);
    } else {
        let notice = clean(&crate::team::strip_ansi(
            diff.lines().next().unwrap_or_default(),
        ));
        write!(frame, "{MUTED}{}{RESET}", prefix(&notice, width)).unwrap();
    }
}

pub(super) fn draw(
    frame: &mut String,
    line: &str,
    added: bool,
    width: usize,
    style: shimmer::ShimmerStyle,
) {
    draw_selected(frame, line, added, width, style, None);
}

pub(super) fn draw_selected(
    frame: &mut String,
    line: &str,
    added: bool,
    width: usize,
    style: shimmer::ShimmerStyle,
    selection: Option<(Range<usize>, &str)>,
) {
    use shimmer::ColorLevel::*;
    let color = match (style.level, style.light, added) {
        (NoColor, _, _) => "",
        (Ansi16, _, true) => "\x1b[30;42m",
        (Ansi16, _, false) => "\x1b[97;41m",
        (Ansi256, true, true) => "\x1b[38;5;22;48;5;194m",
        (Ansi256, true, false) => "\x1b[38;5;88;48;5;224m",
        (Ansi256, false, true) => "\x1b[38;5;194;48;5;22m",
        (Ansi256, false, false) => "\x1b[38;5;224;48;5;52m",
        (TrueColor, true, true) => "\x1b[38;2;20;83;45;48;2;215;249;225m",
        (TrueColor, true, false) => "\x1b[38;2;127;29;29;48;2;255;225;225m",
        (TrueColor, false, true) => "\x1b[38;2;187;247;208;48;2;21;65;45m",
        (TrueColor, false, false) => "\x1b[38;2;254;202;202;48;2;78;32;39m",
    };
    let clipped = line.width() > width && width > 0;
    let shown = prefix(line, width - usize::from(clipped));
    let pad = width - shown.width() - usize::from(clipped);
    if let Some((range, sel_style)) = selection {
        let start = super::selection::clamp_char_boundary(shown, range.start);
        let end = super::selection::clamp_char_boundary(shown, range.end);
        if start < end {
            frame.push_str(RESET);
            if start > 0 {
                write!(frame, "{color}{}", &shown[..start]).unwrap();
            }
            write!(frame, "{sel_style}{}{RESET}", &shown[start..end]).unwrap();
            frame.push_str(color);
            if end < shown.len() {
                frame.push_str(&shown[end..]);
            }
            if clipped {
                frame.push('…');
            }
            frame.extend(std::iter::repeat_n(' ', pad));
            frame.push_str(RESET);
            return;
        }
    }
    write!(frame, "{RESET}{color}{shown}").unwrap();
    if clipped {
        frame.push('…');
    }
    frame.extend(std::iter::repeat_n(' ', pad));
    frame.push_str(RESET);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_preserves_signs_and_clips_sanitized_text_without_color() {
        let diff = "--- f\n+++ f\n@@ -1 +1 @@\n--- old\n+\x1b[31m世界abc\x1b[0m\n";
        let style = shimmer::ShimmerStyle {
            level: shimmer::ColorLevel::NoColor,
            ..Default::default()
        };
        assert_eq!(preview_height(diff), 2);
        let mut frame = String::new();
        preview(&mut frame, diff, 0, 7, style);
        preview(&mut frame, diff, 1, 6, style);
        assert_eq!(frame.replace(RESET, ""), "--- old+世界…");
    }
}
