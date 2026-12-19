//! Ported from fx (https://github.com/vercel-labs/fx), `src/core/indexer/wildmatch.zig`
//! at commit e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! licensed under the Apache License, Version 2.0 (see LICENSE-APACHE-2.0).
//! Changes: translated from Zig to Rust.
//!
//! Port of git's wildmatch (wildmatch.c), used for ignore patterns and config
//! include conditions. Matching is byte-wise and case folding is ASCII-only,
//! as in git. Quirks are preserved on purpose: parity with git matters more
//! than tidiness here.

/// Matching flags, mirroring git's `WM_PATHNAME` and `WM_CASEFOLD`.
#[derive(Clone, Copy, Default)]
pub struct Flags {
    /// `WM_PATHNAME`: `*`, `?` and bracket expressions never match `/`, and
    /// `**` between slashes matches any number of directories.
    pub pathname: bool,
    /// `WM_CASEFOLD`: ASCII case-insensitive matching.
    pub casefold: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Match,
    NoMatch,
    AbortAll,
    AbortToStarStar,
}

/// Recursive steps one match may take. Git's algorithm backtracks
/// exponentially on patterns such as many chained `**/`, and a repository
/// chooses its own ignore patterns, so a match that runs out counts as no
/// match: the path is listed rather than hidden, and the cost per path stays
/// bounded. Ordinary patterns need a small fraction of this.
const MAX_STEPS: u32 = 20_000;

/// Reports whether `text` matches `pattern`. Like git, a NUL byte ends either
/// string.
pub fn wildmatch(pattern: &[u8], text: &[u8], flags: Flags) -> bool {
    let mut budget = MAX_STEPS;
    do_wild(pattern, 0, text, 0, flags, &mut budget) == Outcome::Match
}

fn at(s: &[u8], i: usize) -> u8 {
    if i < s.len() { s[i] } else { 0 }
}

fn lower(c: u8) -> u8 {
    c.to_ascii_lowercase()
}

fn is_glob_special(c: u8) -> bool {
    matches!(c, b'*' | b'?' | b'[' | b'\\')
}

fn has_slash_from(s: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < s.len() && s[i] != 0 {
        if s[i] == b'/' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn do_wild(
    pattern: &[u8],
    p_start: usize,
    text: &[u8],
    t_start: usize,
    flags: Flags,
    budget: &mut u32,
) -> Outcome {
    if *budget == 0 {
        return Outcome::AbortAll;
    }
    *budget -= 1;
    let mut p = p_start;
    let mut t = t_start;
    while at(pattern, p) != 0 {
        'step: {
            let mut p_ch = at(pattern, p);
            let mut t_ch = at(text, t);
            if t_ch == 0 && p_ch != b'*' {
                return Outcome::AbortAll;
            }
            if flags.casefold {
                t_ch = lower(t_ch);
                p_ch = lower(p_ch);
            }
            match p_ch {
                b'\\' => {
                    // Literal match with the following character, which git does
                    // not case-fold.
                    p += 1;
                    if t_ch != at(pattern, p) {
                        return Outcome::NoMatch;
                    }
                }
                b'?' => {
                    if flags.pathname && t_ch == b'/' {
                        return Outcome::NoMatch;
                    }
                }
                b'*' => {
                    p += 1;
                    let match_slash = if at(pattern, p) == b'*' {
                        let prev_is_boundary = p < p_start + 2 || pattern[p - 2] == b'/';
                        while at(pattern, p) == b'*' {
                            p += 1;
                        }
                        let next = at(pattern, p);
                        if prev_is_boundary
                            && (next == 0
                                || next == b'/'
                                || (next == b'\\' && at(pattern, p + 1) == b'/'))
                        {
                            // `**/` may match no directories at all.
                            if next == b'/'
                                && do_wild(pattern, p + 1, text, t, flags, budget) == Outcome::Match
                            {
                                return Outcome::Match;
                            }
                            true
                        } else {
                            !flags.pathname
                        }
                    } else {
                        !flags.pathname
                    };

                    let next = at(pattern, p);
                    if next == 0 {
                        // A trailing `**` matches everything; a trailing `*` only
                        // when no slash remains.
                        if !match_slash && has_slash_from(text, t).is_some() {
                            return Outcome::NoMatch;
                        }
                        return Outcome::Match;
                    } else if !match_slash && next == b'/' {
                        // One `*` followed by a slash matches the next directory;
                        // the loop's increment consumes both slashes.
                        t = match has_slash_from(text, t) {
                            Some(slash) => slash,
                            None => return Outcome::NoMatch,
                        };
                        break 'step;
                    }

                    loop {
                        if t_ch == 0 {
                            break;
                        }
                        // Skip ahead to the next occurrence of a literal that
                        // follows the asterisk.
                        if !is_glob_special(at(pattern, p)) {
                            let mut literal = at(pattern, p);
                            if flags.casefold {
                                literal = lower(literal);
                            }
                            loop {
                                t_ch = at(text, t);
                                if t_ch == 0 {
                                    break;
                                }
                                if !match_slash && t_ch == b'/' {
                                    break;
                                }
                                if flags.casefold {
                                    t_ch = lower(t_ch);
                                }
                                if t_ch == literal {
                                    break;
                                }
                                t += 1;
                            }
                            if t_ch != literal {
                                return if match_slash {
                                    Outcome::AbortAll
                                } else {
                                    Outcome::AbortToStarStar
                                };
                            }
                        }
                        let matched = do_wild(pattern, p, text, t, flags, budget);
                        match matched {
                            Outcome::NoMatch => {
                                if !match_slash && t_ch == b'/' {
                                    return Outcome::AbortToStarStar;
                                }
                            }
                            _ => {
                                if !match_slash || matched != Outcome::AbortToStarStar {
                                    return matched;
                                }
                            }
                        }
                        t += 1;
                        t_ch = at(text, t);
                    }
                    return Outcome::AbortAll;
                }
                b'[' => {
                    p += 1;
                    p_ch = at(pattern, p);
                    if p_ch == b'^' {
                        p_ch = b'!';
                    }
                    let negated = p_ch == b'!';
                    if negated {
                        p += 1;
                        p_ch = at(pattern, p);
                    }
                    let mut prev_ch: u8 = 0;
                    let mut matched = false;
                    // Mirrors git's do-while: the first member may be `]`.
                    loop {
                        if p_ch == 0 {
                            return Outcome::AbortAll;
                        }
                        if p_ch == b'\\' {
                            p += 1;
                            p_ch = at(pattern, p);
                            if p_ch == 0 {
                                return Outcome::AbortAll;
                            }
                            if t_ch == p_ch {
                                matched = true;
                            }
                        } else if p_ch == b'-'
                            && prev_ch != 0
                            && at(pattern, p + 1) != 0
                            && at(pattern, p + 1) != b']'
                        {
                            p += 1;
                            p_ch = at(pattern, p);
                            if p_ch == b'\\' {
                                p += 1;
                                p_ch = at(pattern, p);
                                if p_ch == 0 {
                                    return Outcome::AbortAll;
                                }
                            }
                            if (prev_ch..=p_ch).contains(&t_ch) {
                                matched = true;
                            } else if flags.casefold && t_ch.is_ascii_lowercase() {
                                let upper = t_ch.to_ascii_uppercase();
                                if (prev_ch..=p_ch).contains(&upper) {
                                    matched = true;
                                }
                            }
                            p_ch = 0;
                        } else if p_ch == b'[' && at(pattern, p + 1) == b':' {
                            p += 2;
                            let class_start = p;
                            while at(pattern, p) != 0 && at(pattern, p) != b']' {
                                p += 1;
                            }
                            p_ch = at(pattern, p);
                            if p_ch == 0 {
                                return Outcome::AbortAll;
                            }
                            if p < class_start + 1 || pattern[p - 1] != b':' {
                                // No closing `:]`: treat `[` as a plain member.
                                p = class_start - 2;
                                p_ch = b'[';
                                if t_ch == p_ch {
                                    matched = true;
                                }
                            } else {
                                let class = &pattern[class_start..p - 1];
                                match class_matches(class, t_ch, flags.casefold) {
                                    Some(true) => matched = true,
                                    Some(false) => {}
                                    None => return Outcome::AbortAll,
                                }
                                p_ch = 0;
                            }
                        } else if t_ch == p_ch {
                            matched = true;
                        }
                        prev_ch = p_ch;
                        p += 1;
                        p_ch = at(pattern, p);
                        if p_ch == b']' {
                            break;
                        }
                    }
                    if matched == negated || (flags.pathname && t_ch == b'/') {
                        return Outcome::NoMatch;
                    }
                }
                _ => {
                    if t_ch != p_ch {
                        return Outcome::NoMatch;
                    }
                }
            }
        }
        t += 1;
        p += 1;
    }
    if at(text, t) != 0 {
        Outcome::NoMatch
    } else {
        Outcome::Match
    }
}

/// Returns whether `c` belongs to the POSIX class, or `None` for an unknown
/// class name, which git treats as a malformed pattern.
fn class_matches(class: &[u8], c: u8, casefold: bool) -> Option<bool> {
    match class {
        b"alnum" => Some(c.is_ascii_alphanumeric()),
        b"alpha" => Some(c.is_ascii_alphabetic()),
        b"blank" => Some(c == b' ' || c == b'\t'),
        b"cntrl" => Some(c < 0x20 || c == 0x7f),
        b"digit" => Some(c.is_ascii_digit()),
        b"graph" => Some((0x21..0x7f).contains(&c)),
        b"lower" => Some(c.is_ascii_lowercase()),
        b"print" => Some((0x20..0x7f).contains(&c)),
        b"punct" => Some((0x21..0x7f).contains(&c) && !c.is_ascii_alphanumeric()),
        b"space" => Some(matches!(c, b' ' | b'\t' | b'\n' | b'\r')),
        b"upper" => Some(c.is_ascii_uppercase() || (casefold && c.is_ascii_lowercase())),
        b"xdigit" => Some(c.is_ascii_hexdigit()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! expect_cases {
        ($flags:expr, $($pattern:expr => $text:expr => $expected:expr),+ $(,)?) => {
            $(
                assert_eq!(
                    wildmatch($pattern, $text, $flags),
                    $expected,
                    "pattern={:?} text={:?}",
                    $pattern,
                    $text
                );
            )+
        };
    }

    #[test]
    fn wildmatch_literal_single_character_and_bracket_rules() {
        expect_cases!(
            Flags { pathname: true, casefold: false },
            b"foo" => b"foo" => true,
            b"foo" => b"bar" => false,
            b"" => b"" => true,
            b"???" => b"foo" => true,
            b"??" => b"foo" => false,
            b"*" => b"foo" => true,
            b"f*" => b"foo" => true,
            b"*f" => b"foo" => false,
            b"*foo*" => b"foo" => true,
            b"*ob*a*r*" => b"foobar" => true,
            b"*ab" => b"aaaaaaabababab" => true,
            b"foo\\*" => b"foo*" => true,
            b"foo\\*bar" => b"foobar" => false,
            b"f\\\\oo" => b"f\\oo" => true,
            b"*[al]?" => b"ball" => true,
            b"[ten]" => b"ten" => false,
            b"t[a-g]n" => b"ten" => true,
            b"t[!a-g]n" => b"ten" => false,
            b"t[!a-g]n" => b"ton" => true,
            b"t[^a-g]n" => b"ton" => true,
            b"a[]]b" => b"a]b" => true,
            b"a[]-]b" => b"a-b" => true,
            b"a[]-]b" => b"aab" => false,
            b"a[]a-]b" => b"aab" => true,
            b"]" => b"]" => true,
            b"[[:digit:]]x" => b"7x" => true,
            b"[[:digit:]]x" => b"ax" => false,
            b"[[:bogus:]]" => b"a" => false,
            b"[abc" => b"a" => false,
        );
    }

    #[test]
    fn wildmatch_pathname_rules_for_slashes_and_double_asterisks() {
        expect_cases!(
            Flags { pathname: true, casefold: false },
            b"foo*bar" => b"foo/baz/bar" => false,
            b"foo**bar" => b"foo/baz/bar" => false,
            b"foo**bar" => b"foobazbar" => true,
            b"foo/**/bar" => b"foo/baz/bar" => true,
            b"foo/**/bar" => b"foo/b/a/z/bar" => true,
            b"foo/**/bar" => b"foo/bar" => true,
            b"foo/**/**/bar" => b"foo/bar" => true,
            b"foo?bar" => b"foo/bar" => false,
            b"foo[/]bar" => b"foo/bar" => false,
            b"foo[^a-z]bar" => b"foo/bar" => false,
            b"**/foo" => b"foo" => true,
            b"**/foo" => b"bar/baz/foo" => true,
            b"*/foo" => b"bar/baz/foo" => false,
            b"**/bar*" => b"foo/bar/baz" => false,
            b"**/bar/*" => b"deep/foo/bar/baz" => true,
            b"**/bar/*" => b"deep/foo/bar/baz/" => false,
            b"**/bar/**" => b"deep/foo/bar/baz/" => true,
            b"**/bar/*" => b"deep/foo/bar" => false,
            b"**/bar**" => b"foo/bar/baz" => false,
            b"*/bar/**" => b"foo/bar/baz/x" => true,
            b"*/bar/**" => b"deep/foo/bar/baz/x" => false,
            b"**" => b"a/b/c" => true,
            b"a/*" => b"a/b/c" => false,
        );
    }

    #[test]
    fn wildmatch_case_folding_is_ascii_only_and_keeps_gits_escape_quirk() {
        expect_cases!(
            Flags { pathname: true, casefold: true },
            b"FOO" => b"foo" => true,
            b"f*O" => b"Foo" => true,
            b"[a-c]x" => b"Bx" => true,
            b"[[:upper:]]x" => b"bx" => true,
            // git compares an escaped character without folding it.
            b"\\Ax" => b"ax" => false,
            b"\xc3\x89" => b"\xc3\xa9" => false,
        );
    }

    #[test]
    fn wildmatch_stops_at_a_nul_byte_like_gits_c_strings() {
        assert!(wildmatch(
            b"ab\x00zz",
            b"ab",
            Flags {
                pathname: true,
                casefold: false
            }
        ));
        // A NUL in the text ends the text just as well.
        assert!(wildmatch(
            b"ab",
            b"ab\x00zz",
            Flags {
                pathname: true,
                casefold: false
            }
        ));
        assert!(!wildmatch(
            b"abc",
            b"ab\x00c",
            Flags {
                pathname: true,
                casefold: false
            }
        ));
    }

    fn repeat(text: &[u8], count: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len() * count);
        for _ in 0..count {
            out.extend_from_slice(text);
        }
        out
    }

    #[test]
    fn hostile_patterns_stop_at_the_step_budget_instead_of_backtracking_forever() {
        let mut long_text = repeat(b"a/", 200);
        long_text.push(b'b');
        let mut star_slash = repeat(b"*/", 40);
        star_slash.push(b'c');
        let mut star_star_slash = repeat(b"**/", 30);
        star_star_slash.push(b'c');
        let hostile = [
            star_slash,
            star_star_slash,
            b"*a*a*a*a*a*a*a*a*a*a*a*a*c".to_vec(),
            b"a/**/a/**/a/**/a/**/a/**/a/**/c".to_vec(),
        ];
        for pattern in &hostile {
            assert!(!wildmatch(
                pattern,
                &long_text,
                Flags {
                    pathname: true,
                    casefold: false
                }
            ));
            assert!(!wildmatch(pattern, &long_text, Flags::default()));
        }
        // Ordinary patterns on a long path still match.
        assert!(wildmatch(
            b"**/b",
            &long_text,
            Flags {
                pathname: true,
                casefold: false
            }
        ));
        assert!(wildmatch(
            b"a/**/a/b",
            &long_text,
            Flags {
                pathname: true,
                casefold: false
            }
        ));
    }
}
