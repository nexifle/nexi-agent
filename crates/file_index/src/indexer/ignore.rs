//! Ported from fx (https://github.com/vercel-labs/fx), `src/core/indexer/ignore.zig`
//! at commit e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! licensed under the Apache License, Version 2.0 (see LICENSE-APACHE-2.0).
//! Changes: translated from Zig to Rust.
//!
//! Gitignore pattern lists and exclusion decisions, ported from git's dir.c:
//! line parsing (BOM, CRLF, comments, escaped trailing spaces), negation,
//! directory-only patterns, basename versus anchored matching (including
//! git's literal-prefix split), and last-match precedence across sources.

use super::wildmatch::{Flags, wildmatch};

/// Largest pattern file read, per source.
pub const MAX_PATTERN_FILE_BYTES: usize = 1024 * 1024;

/// A single parsed gitignore pattern.
pub struct Pattern {
    /// Pattern bytes without a leading `!` or a trailing `/`; escapes kept.
    text: Vec<u8>,
    /// Length of the leading part free of glob characters (git's
    /// `nowildcardlen`), never more than `text.len()`.
    literal_len: usize,
    negative: bool,
    must_be_dir: bool,
    /// No slash in `text`: the pattern matches a basename at any depth.
    basename_only: bool,
}

/// The parsed patterns of one gitignore source.
pub struct PatternList {
    /// Directory the list belongs to, relative to the worktree root, ending
    /// in `/`; empty for root-level sources such as `info/exclude`.
    base: Vec<u8>,
    patterns: Vec<Pattern>,
}

impl PatternList {
    /// Parses gitignore `contents` for the directory `base` (relative, empty
    /// or ending in `/`).
    pub fn parse(base: &[u8], contents: &[u8]) -> PatternList {
        debug_assert!(base.is_empty() || base[base.len() - 1] == b'/');
        let mut patterns = Vec::new();
        let mut rest = contents;
        if rest.starts_with(b"\xef\xbb\xbf") {
            rest = &rest[3..];
        }
        for raw_line in rest.split(|b| *b == b'\n') {
            let mut line = raw_line;
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if let Some(nul) = line.iter().position(|b| *b == 0) {
                line = &line[..nul];
            }
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            line = trim_trailing_spaces(line);
            if let Some(pattern) = parse_pattern(line) {
                patterns.push(pattern);
            }
        }
        PatternList {
            base: base.to_vec(),
            patterns,
        }
    }

    /// Directory the list belongs to, relative to the worktree root, ending
    /// in `/`; empty for root-level sources such as `info/exclude`.
    pub fn base(&self) -> &[u8] {
        &self.base
    }

    /// Number of patterns parsed from the source.
    pub fn patterns_len(&self) -> usize {
        self.patterns.len()
    }
}

/// git's trim_trailing_spaces: drops unescaped trailing spaces (not tabs).
fn trim_trailing_spaces(line: &[u8]) -> &[u8] {
    let mut last_space: Option<usize> = None;
    let mut i: usize = 0;
    while i < line.len() {
        match line[i] {
            b' ' => {
                if last_space.is_none() {
                    last_space = Some(i);
                }
            }
            b'\\' => {
                i += 1;
                if i >= line.len() {
                    return line;
                }
                last_space = None;
            }
            _ => last_space = None,
        }
        i += 1;
    }
    last_space.map_or(line, |cut| &line[..cut])
}

/// git's parse_path_pattern. Returns `None` for a pattern that can never match.
fn parse_pattern(line: &[u8]) -> Option<Pattern> {
    let mut text = line;
    let mut negative = false;
    if text.first() == Some(&b'!') {
        negative = true;
        text = &text[1..];
    }
    let mut must_be_dir = false;
    if text.last() == Some(&b'/') {
        must_be_dir = true;
        text = &text[..text.len() - 1];
    }
    if text.is_empty() {
        return None;
    }
    Some(Pattern {
        text: text.to_vec(),
        literal_len: literal_length(text).min(text.len()),
        negative,
        must_be_dir,
        basename_only: !text.contains(&b'/'),
    })
}

fn literal_length(text: &[u8]) -> usize {
    for (i, &c) in text.iter().enumerate() {
        if matches!(c, b'*' | b'?' | b'[' | b'\\') {
            return i;
        }
    }
    text.len()
}

/// The outcome of matching a path against a set of pattern lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// No pattern matched.
    None,
    Excluded,
    /// The last matching pattern was a negation.
    Included,
}

/// Returns the decision of the last pattern that matches `path` (relative to
/// the worktree root, no leading or trailing slash). `lists` run from lowest
/// to highest precedence: the global excludes file, then `info/exclude`,
/// then `.gitignore` files from the root down. Lists whose `base` does not
/// contain `path` are skipped. This decides `path` alone; callers walking a
/// tree stop at excluded directories, as git does.
pub fn decide(lists: &[&PatternList], path: &[u8], is_dir: bool, fold_case: bool) -> Decision {
    let basename = match path.iter().rposition(|b| *b == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    };
    let mut result = Decision::None;
    for list in lists {
        if !list.base.is_empty()
            && (path.len() <= list.base.len()
                || !eql_fold(&path[..list.base.len()], &list.base, fold_case))
        {
            continue;
        }
        for pattern in &list.patterns {
            if pattern.must_be_dir && !is_dir {
                continue;
            }
            let matched = if pattern.basename_only {
                match_basename(pattern, basename, fold_case)
            } else {
                match_pathname(pattern, path, &list.base, fold_case)
            };
            if matched {
                result = if pattern.negative {
                    Decision::Included
                } else {
                    Decision::Excluded
                };
            }
        }
    }
    result
}

/// Reports whether `path` is excluded, including through an excluded
/// ancestor directory, which git never looks inside.
pub fn is_path_excluded(
    lists: &[&PatternList],
    path: &[u8],
    is_dir: bool,
    fold_case: bool,
) -> bool {
    let mut i: usize = 0;
    while let Some(offset) = path[i..].iter().position(|b| *b == b'/') {
        let slash = i + offset;
        if decide(lists, &path[..slash], true, fold_case) == Decision::Excluded {
            return true;
        }
        i = slash + 1;
    }
    decide(lists, path, is_dir, fold_case) == Decision::Excluded
}

/// git's match_basename. Basenames contain no slash, so WM_PATHNAME is moot.
fn match_basename(pattern: &Pattern, basename: &[u8], fold_case: bool) -> bool {
    if pattern.literal_len == pattern.text.len() {
        return eql_fold(&pattern.text, basename, fold_case);
    }
    wildmatch(
        &pattern.text,
        basename,
        Flags {
            pathname: false,
            casefold: fold_case,
        },
    )
}

/// git's match_pathname, keeping its literal-prefix split: the literal head
/// is compared directly and only the remainder goes through wildmatch, so a
/// remainder that starts with `**` is treated as a leading `**`.
fn match_pathname(pattern: &Pattern, path: &[u8], base: &[u8], fold_case: bool) -> bool {
    let mut text = pattern.text.as_slice();
    let mut literal_len = pattern.literal_len;
    if text.first() == Some(&b'/') {
        text = &text[1..];
        literal_len = literal_len.saturating_sub(1);
    }
    // `base` ends in `/`, or is empty; `decide` already checked the prefix.
    let mut name = &path[base.len()..];
    if literal_len > 0 {
        if literal_len > name.len() {
            return false;
        }
        if !eql_fold(&text[..literal_len], &name[..literal_len], fold_case) {
            return false;
        }
        text = &text[literal_len..];
        name = &name[literal_len..];
        if text.is_empty() && name.is_empty() {
            return true;
        }
    }
    wildmatch(
        text,
        name,
        Flags {
            pathname: true,
            casefold: fold_case,
        },
    )
}

fn eql_fold(a: &[u8], b: &[u8], fold_case: bool) -> bool {
    if fold_case {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_file_limit_is_one_mebibyte() {
        assert_eq!(MAX_PATTERN_FILE_BYTES, 1024 * 1024);
    }

    #[test]
    fn gitignore_parsing_handles_comments_escapes_trailing_spaces_bom_and_crlf() {
        let list = PatternList::parse(
            b"",
            b"# comment\n\n\\#hash\n\\!bang\ntrail   \nkeep\\ \n!neg\ndir/\n/anchored\n  \n",
        );
        let texts: [&[u8]; 7] = [
            b"\\#hash",
            b"\\!bang",
            b"trail",
            b"keep\\ ",
            b"neg",
            b"dir",
            b"/anchored",
        ];
        assert_eq!(texts.len(), list.patterns_len());
        for (expected, pattern) in texts.iter().zip(&list.patterns) {
            assert_eq!(*expected, pattern.text.as_slice());
        }
        assert!(list.patterns[4].negative);
        assert!(list.patterns[5].must_be_dir);
        assert!(!list.patterns[6].basename_only);
        assert!(list.base().is_empty());

        let crlf = PatternList::parse(b"", b"\xef\xbb\xbfa.log\r\nb\r\n");
        assert_eq!(2, crlf.patterns.len());
        assert_eq!(crlf.patterns[0].text.as_slice(), b"a.log".as_slice());
        assert_eq!(crlf.patterns[1].text.as_slice(), b"b".as_slice());
    }

    #[test]
    fn gitignore_lines_stop_at_a_nul_byte() {
        let list = PatternList::parse(b"", b"a\x00b\nc\n");
        assert_eq!(2, list.patterns_len());
        assert_eq!(list.patterns[0].text.as_slice(), b"a".as_slice());
        assert_eq!(list.patterns[1].text.as_slice(), b"c".as_slice());
    }

    #[test]
    fn gitignore_decisions_follow_gits_basename_anchoring_and_directory_rules() {
        let root = PatternList::parse(
            b"",
            b"*.log\n/top.txt\nbuild/\ndocs/*.md\na/**/z\n\\#literal\nkeep\\ \n",
        );
        let lists = [&root];
        let cases: [(&[u8], bool, Decision); 14] = [
            (b"x.log", false, Decision::Excluded),
            (b"deep/er/x.log", false, Decision::Excluded),
            (b"top.txt", false, Decision::Excluded),
            (b"sub/top.txt", false, Decision::None),
            (b"build", true, Decision::Excluded),
            (b"build", false, Decision::None),
            (b"sub/build", true, Decision::Excluded),
            (b"docs/a.md", false, Decision::Excluded),
            (b"docs/sub/a.md", false, Decision::None),
            (b"a/z", false, Decision::Excluded),
            (b"a/b/c/z", false, Decision::Excluded),
            (b"#literal", false, Decision::Excluded),
            (b"keep ", false, Decision::Excluded),
            (b"keep", false, Decision::None),
        ];
        for (path, is_dir, expected) in cases {
            let actual = decide(&lists, path, is_dir, false);
            assert_eq!(expected, actual, "path={path:?} dir={is_dir}");
        }
    }

    #[test]
    fn gitignore_precedence_deeper_lists_win_negation_re_includes_excluded_parents_stay_excluded() {
        let global = PatternList::parse(b"", b"*.tmp\nsecret\n");
        let info = PatternList::parse(b"", b"!keep.tmp\n");
        let root = PatternList::parse(b"", b"logs/\n*.out\n!important.out\n");
        let sub = PatternList::parse(b"sub/", b"!x.tmp\n/only-here\n");
        let lists = [&global, &info, &root, &sub];

        assert_eq!(Decision::Excluded, decide(&lists, b"a.tmp", false, false));
        assert_eq!(
            Decision::Included,
            decide(&lists, b"keep.tmp", false, false)
        );
        assert_eq!(
            Decision::Included,
            decide(&lists, b"sub/x.tmp", false, false)
        );
        assert_eq!(Decision::Excluded, decide(&lists, b"x.tmp", false, false));
        assert_eq!(
            Decision::Included,
            decide(&lists, b"important.out", false, false)
        );
        assert_eq!(
            Decision::Excluded,
            decide(&lists, b"sub/only-here", false, false)
        );
        // A sub list never applies to the directory that holds it.
        assert_eq!(Decision::None, decide(&lists, b"only-here", false, false));
        // Re-including a file inside an excluded directory does not work in git.
        let reinclude = PatternList::parse(b"", b"logs/\n!logs/keep.txt\n");
        let reinclude_lists = [&reinclude];
        assert!(is_path_excluded(
            &reinclude_lists,
            b"logs/keep.txt",
            false,
            false
        ));
        assert!(is_path_excluded(&lists, b"logs/a/b.txt", false, false));
        assert!(!is_path_excluded(&lists, b"src/a.txt", false, false));
    }

    #[test]
    fn gitignore_case_folding_applies_to_patterns_and_list_bases() {
        let root = PatternList::parse(b"", b"*.LOG\n/Build/\n");
        let sub = PatternList::parse(b"Sub/", b"x\n");
        let lists = [&root, &sub];
        assert_eq!(Decision::Excluded, decide(&lists, b"a.log", false, true));
        assert_eq!(Decision::None, decide(&lists, b"a.log", false, false));
        assert_eq!(Decision::Excluded, decide(&lists, b"build", true, true));
        assert_eq!(Decision::Excluded, decide(&lists, b"sub/x", false, true));
        assert_eq!(Decision::None, decide(&lists, b"sub/x", false, false));
    }

    #[test]
    fn gitignore_keeps_gits_literal_prefix_split_before_double_asterisks() {
        // Literal head `a`, remainder `**/b` matched as a leading `**/`, so the
        // pattern crosses a slash that a plain wildmatch of `a**/b` would not.
        // Verified against git 2.50: both paths below are ignored.
        let root = PatternList::parse(b"", b"a**/b\nfoo/**\n");
        let lists = [&root];
        assert_eq!(Decision::Excluded, decide(&lists, b"a/x/b", false, false));
        assert_eq!(Decision::Excluded, decide(&lists, b"ax/b", false, false));
        assert_eq!(Decision::Excluded, decide(&lists, b"foo/x/y", false, false));
        assert_eq!(Decision::None, decide(&lists, b"foo", true, false));
        assert!(!wildmatch(
            b"a**/b",
            b"a/x/b",
            Flags {
                pathname: true,
                casefold: false,
            }
        ));
    }
}
