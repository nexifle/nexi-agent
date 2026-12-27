//! Line diff behind the chat's edit preview and inspector.
//!
//! Only changed lines and their context are emitted. Inputs too large for the
//! line table fall back to trimming the common prefix and suffix, then to
//! splitting on lines unique to both sides, so distant edits still show as
//! separate hunks. Every emitted line and the whole diff are bounded, so one
//! huge change cannot flood the transcript or the session journal.

use std::collections::HashMap;

/// Unchanged lines kept around each change.
const CONTEXT: usize = 3;
/// Combined line count above which the line table is skipped.
const MAX_INDEXED_LINES: usize = 16_384;
/// Combined line budget for the larger anchor-based fallback.
const MAX_FALLBACK_LINES: usize = 262_144;
/// Cell budget of the line table.
const MAX_MATRIX_CELLS: usize = 1_000_000;
/// Longest line text one row keeps.
const MAX_ROW_BYTES: usize = 4 * 1024;
/// Largest diff the chat keeps.
const MAX_DIFF_BYTES: usize = 256 * 1024;
/// Most rows one diff keeps.
const MAX_ROWS: usize = 2000;
/// Deepest anchor split before the middle is replaced whole.
const MAX_ANCHOR_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Added,
    Removed,
}

struct Row<'a> {
    op: Op,
    text: &'a str,
}

/// Bound even SDK patches: the byte limit alone permits thousands of tiny
/// rows, or a single line too large for the activity inspector.
pub(super) fn for_display(patch: &str) -> String {
    let mut out = String::new();
    for (index, line) in patch.split_inclusive('\n').enumerate() {
        let text = clip(line.trim_end_matches('\n'));
        if index >= MAX_ROWS || out.len() + text.len() + 1 > MAX_DIFF_BYTES {
            out.push_str("⋯ diff truncated\n");
            break;
        }
        out.push_str(&text);
        if line.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Unified UI diff, or `None` for unchanged or unrepresentable inputs.
pub(crate) fn unified(path: &str, old: &str, new: &str) -> Option<String> {
    // Do not build a file-sized row table for millions of short lines.
    // Control characters in a path could also forge additional patch rows.
    if path.contains(['\n', '\r', '\t'])
        || old
            .lines()
            .chain(new.lines())
            .nth(MAX_FALLBACK_LINES)
            .is_some()
    {
        return None;
    }
    let rows = rows(old, new);
    let changes: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.op != Op::Equal)
        .map(|(index, _)| index)
        .collect();
    if changes.is_empty() {
        return None;
    }
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for &index in &changes {
        let start = index.saturating_sub(CONTEXT);
        let end = (index + CONTEXT + 1).min(rows.len());
        match hunks.last_mut() {
            Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
            _ => hunks.push((start, end)),
        }
    }
    let mut out = format!("--- {path}\n+++ {path}\n");
    let mut written_rows = 0;
    let mut written_changes = 0;
    let (mut old_before, mut new_before, mut prior) = (0, 0, 0);
    for &(start, end) in &hunks {
        let (old_gap, new_gap) = counts(&rows[prior..start]);
        old_before += old_gap;
        new_before += new_gap;
        prior = start;
        let (old_count, new_count) = counts(&rows[start..end]);
        // Line numbers are 1-based; an empty side keeps the line before it.
        let old_start = old_before + usize::from(old_count > 0);
        let new_start = new_before + usize::from(new_count > 0);
        let header = format!(
            "@@ -{old_start}{} +{new_start}{} @@\n",
            range(old_count),
            range(new_count),
        );
        if out.len() + header.len() > MAX_DIFF_BYTES || written_rows >= MAX_ROWS {
            break;
        }
        out.push_str(&header);
        for row in &rows[start..end] {
            let sign = match row.op {
                Op::Equal => ' ',
                Op::Added => '+',
                Op::Removed => '-',
            };
            let line = format!("{sign}{}\n", clip(row.text));
            if out.len() + line.len() > MAX_DIFF_BYTES || written_rows >= MAX_ROWS {
                break;
            }
            out.push_str(&line);
            written_rows += 1;
            written_changes += usize::from(row.op != Op::Equal);
        }
        if written_rows >= MAX_ROWS || out.len() + 32 > MAX_DIFF_BYTES {
            break;
        }
    }
    let remaining = changes.len() - written_changes;
    if remaining > 0 {
        out.push_str(&format!("⋯ {remaining} more changed lines\n"));
    }
    Some(out)
}

/// Trailing count of one hunk side; git omits a count of one and keeps zero.
fn range(count: usize) -> String {
    match count {
        0 => ",0".to_owned(),
        1 => String::new(),
        count => format!(",{count}"),
    }
}

fn counts(rows: &[Row<'_>]) -> (usize, usize) {
    let mut old = 0;
    let mut new = 0;
    for row in rows {
        match row.op {
            Op::Equal => {
                old += 1;
                new += 1;
            }
            Op::Removed => old += 1,
            Op::Added => new += 1,
        }
    }
    (old, new)
}

/// Keeps the head of one over-long line so the row still reads as a change.
fn clip(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() <= MAX_ROW_BYTES {
        return text.into();
    }
    let mut end = MAX_ROW_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end]).into()
}

fn rows<'a>(old: &'a str, new: &'a str) -> Vec<Row<'a>> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let cells = old_lines
        .len()
        .saturating_add(1)
        .saturating_mul(new_lines.len().saturating_add(1));
    if old_lines.len() + new_lines.len() > MAX_INDEXED_LINES || cells > MAX_MATRIX_CELLS {
        anchored(&old_lines, &new_lines)
    } else {
        table(&old_lines, &new_lines)
    }
}

/// Longest common subsequence of lines, walked back into rows.
fn table<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Row<'a>> {
    let stride = new.len() + 1;
    let mut cells = vec![0u32; (old.len() + 1) * stride];
    for (i, old_line) in old.iter().enumerate() {
        for (j, new_line) in new.iter().enumerate() {
            cells[(i + 1) * stride + j + 1] = if old_line == new_line {
                cells[i * stride + j] + 1
            } else {
                cells[i * stride + j + 1].max(cells[(i + 1) * stride + j])
            };
        }
    }
    let mut rows = Vec::with_capacity(old.len() + new.len());
    let (mut i, mut j) = (old.len(), new.len());
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && old[i - 1] == new[j - 1] {
            rows.push(Row {
                op: Op::Equal,
                text: old[i - 1],
            });
            i -= 1;
            j -= 1;
        } else if j > 0 && (i == 0 || cells[i * stride + j - 1] >= cells[(i - 1) * stride + j]) {
            rows.push(Row {
                op: Op::Added,
                text: new[j - 1],
            });
            j -= 1;
        } else {
            rows.push(Row {
                op: Op::Removed,
                text: old[i - 1],
            });
            i -= 1;
        }
    }
    rows.reverse();
    rows
}

/// Fallback for files past the table bounds: the shared head and tail stay
/// equal and lines unique on both sides split the middle, so distant edits
/// still show as separate hunks.
fn anchored<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Row<'a>> {
    let mut rows = Vec::with_capacity(old.len() + new.len());
    walk(old, new, 0, &mut rows);
    rows
}

fn walk<'a>(old: &[&'a str], new: &[&'a str], depth: usize, rows: &mut Vec<Row<'a>>) {
    let shared = old.len().min(new.len());
    let mut prefix = 0;
    while prefix < shared && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while prefix + suffix < shared && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    rows.extend(old[..prefix].iter().map(|text| Row {
        op: Op::Equal,
        text,
    }));
    let middle_old = &old[prefix..old.len() - suffix];
    let middle_new = &new[prefix..new.len() - suffix];
    match anchor(middle_old, middle_new, depth) {
        Some((i, j)) => {
            walk(&middle_old[..i], &middle_new[..j], depth + 1, rows);
            rows.push(Row {
                op: Op::Equal,
                text: middle_old[i],
            });
            walk(&middle_old[i + 1..], &middle_new[j + 1..], depth + 1, rows);
        }
        None => {
            rows.extend(middle_old.iter().map(|text| Row {
                op: Op::Removed,
                text,
            }));
            rows.extend(middle_new.iter().map(|text| Row {
                op: Op::Added,
                text,
            }));
        }
    }
    rows.extend(old[old.len() - suffix..].iter().map(|text| Row {
        op: Op::Equal,
        text,
    }));
}

/// A line that occurs exactly once on each side still anchors the diff.
fn anchor(old: &[&str], new: &[&str], depth: usize) -> Option<(usize, usize)> {
    if depth >= MAX_ANCHOR_DEPTH || old.is_empty() || new.is_empty() {
        return None;
    }
    let mut seen: HashMap<&str, (usize, usize, usize, usize)> = HashMap::new();
    for (index, line) in old.iter().enumerate() {
        let entry = seen.entry(line).or_insert((0, 0, 0, 0));
        entry.0 += 1;
        entry.1 = index;
    }
    for (index, line) in new.iter().enumerate() {
        let entry = seen.entry(line).or_insert((0, 0, 0, 0));
        entry.2 += 1;
        entry.3 = index;
    }
    old.iter().enumerate().find_map(|(index, line)| {
        let &(old_count, _, new_count, new_index) = seen.get(line)?;
        (old_count == 1 && new_count == 1).then_some((index, new_index))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_patch_is_bounded_by_row_and_line_limits() {
        assert_eq!(for_display("-x\n+y\n"), "-x\n+y\n");
        let long = for_display(&"a".repeat(MAX_ROW_BYTES + 1));
        assert!(long.ends_with('…'));
        let many = for_display(&"+x\n".repeat(MAX_ROWS + 1));
        assert_eq!(many.lines().count(), MAX_ROWS + 1);
        assert!(many.ends_with("diff truncated\n"));
    }

    #[test]
    fn small_change_matches_git_style_output() {
        assert_eq!(
            unified("a.txt", "old\n", "new\n").unwrap(),
            "--- a.txt\n+++ a.txt\n@@ -1 +1 @@\n-old\n+new\n"
        );
        assert!(unified("a.txt", "same\n", "same\n").is_none());
    }

    #[test]
    fn unchanged_runs_collapse_between_hunks() {
        let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let new = old
            .replace("line 2\n", "line two\n")
            .replace("line 19\n", "line nineteen\n");
        let diff = unified("a.txt", &old, &new).unwrap();
        assert!(
            diff.contains("@@ -1,5 +1,5 @@\n line 1\n-line 2\n+line two\n line 3"),
            "{diff}"
        );
        assert!(
            diff.contains(
                "@@ -16,5 +16,5 @@\n line 16\n line 17\n line 18\n-line 19\n+line nineteen\n line 20"
            ),
            "{diff}"
        );
        assert!(!diff.contains(" line 10"), "{diff}");
    }

    #[test]
    fn large_files_use_the_common_prefix_and_suffix() {
        let old: String = (1..=9000).map(|n| format!("line {n}\n")).collect();
        let new = old.replace("line 5000\n", "line five thousand\n");
        let diff = unified("big.txt", &old, &new).unwrap();
        assert_eq!(
            diff,
            "--- big.txt\n+++ big.txt\n@@ -4997,7 +4997,7 @@\n line 4997\n line 4998\n line 4999\n-line 5000\n+line five thousand\n line 5001\n line 5002\n line 5003\n"
        );
        assert!(diff.len() < 512, "{}", diff.len());
    }

    #[test]
    fn distant_edits_stay_separate_in_large_files() {
        let old: String = (1..=6000).map(|n| format!("line {n}\n")).collect();
        let new = old
            .replace("line 10\n", "new line 10\n")
            .replace("line 5000\n", "new line 5000\n");
        let diff = unified("big.txt", &old, &new).unwrap();
        assert!(
            diff.contains(
                "@@ -7,7 +7,7 @@\n line 7\n line 8\n line 9\n-line 10\n+new line 10\n line 11"
            ),
            "{diff}"
        );
        assert!(
            diff.contains("@@ -4997,7 +4997,7 @@\n line 4997\n line 4998\n line 4999\n-line 5000\n+new line 5000\n line 5001"),
            "{diff}"
        );
        assert!(!diff.contains(" line 2500"), "{diff}");
        assert!(diff.lines().count() < 30, "{}", diff.lines().count());
    }

    #[test]
    fn overlong_lines_and_diffs_are_bounded() {
        let long = "x".repeat(64 * 1024);
        let diff = unified("a.txt", &format!("{long}\n"), "new\n").unwrap();
        let removed_line = diff.lines().find(|line| line.starts_with("-x")).unwrap();
        assert_eq!(removed_line.len(), MAX_ROW_BYTES + "…".len() + 1);
        assert!(removed_line.ends_with('…'));

        let old: String = (1..=6000).map(|n| format!("old {n}\n")).collect();
        let new: String = (1..=6000).map(|n| format!("new {n}\n")).collect();
        let diff = unified("a.txt", &old, &new).unwrap();
        assert!(diff.len() <= MAX_DIFF_BYTES + 64, "{}", diff.len());
        assert!(
            diff.lines().count() <= MAX_ROWS + 4,
            "{}",
            diff.lines().count()
        );
        assert!(
            diff.ends_with("more changed lines\n"),
            "{}",
            &diff[diff.len() - 60..]
        );
    }
}
