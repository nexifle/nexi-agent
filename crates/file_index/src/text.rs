//! Text safety rules for paths that will be drawn or inserted into the
//! composer. Ported from fx's `src/core/shared/text_utils.zig`
//! (`isTerminalSafe`) and `src/core/input/file_picker_path.zig`
//! (`isRepresentable`), https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0. Changes: translated from Zig to Rust; validity of
//! UTF-8 is carried by `&str` instead of being re-checked byte by byte.

/// Whether `raw` may be drawn as it is: no control byte, no C1 control, and
/// no code point that draws nothing, such as a bidirectional override or a
/// tag character. This is fx's `isTerminalSafe`, which escapes every token
/// that would render differently from its source bytes.
pub fn is_terminal_safe(raw: &str) -> bool {
    raw.chars().all(is_printing)
}

/// Whether `path` can be shown in and inserted from the `@` picker: non-empty
/// and terminal safe.
pub fn is_representable(path: &str) -> bool {
    !path.is_empty() && is_terminal_safe(path)
}

fn is_printing(c: char) -> bool {
    let codepoint = c as u32;
    if codepoint < 0x20 || codepoint == 0x7f {
        return false;
    }
    if codepoint < 0x80 {
        return true;
    }
    !is_non_printing(codepoint)
}

/// fx's `isNonPrintingCodepoint`: C1 controls, the invisible format and
/// direction characters it escapes, the tags block and the supplementary
/// variation selectors.
fn is_non_printing(codepoint: u32) -> bool {
    (0x80..=0x9f).contains(&codepoint)
        || codepoint == 0x061c
        || (0x200b..=0x200f).contains(&codepoint)
        || (0x2028..=0x202e).contains(&codepoint)
        || (0x2060..=0x206f).contains(&codepoint)
        || codepoint == 0xfeff
        || (0xe0000..=0xe007f).contains(&codepoint)
        || (0xe0100..=0xe01ef).contains(&codepoint)
}

#[cfg(test)]
mod tests {
    use super::{is_representable, is_terminal_safe};

    #[test]
    fn plain_and_unicode_names_are_terminal_safe() {
        assert!(is_terminal_safe("src/core/file_index.zig"));
        assert!(is_terminal_safe("caf\u{e9}/\u{4e2d}\u{6587}.md"));
        assert!(is_terminal_safe("emoji-\u{1f600}.txt"));
    }

    #[test]
    fn controls_and_invisible_code_points_are_not_terminal_safe() {
        assert!(!is_terminal_safe("a\nb"));
        assert!(!is_terminal_safe("a\tb"));
        assert!(!is_terminal_safe("a\u{1b}[31mb"));
        assert!(!is_terminal_safe("a\u{7f}b"));
        assert!(!is_terminal_safe("a\u{9b}b"));
        assert!(!is_terminal_safe("a\u{202e}b"));
        assert!(!is_terminal_safe("a\u{200b}b"));
        assert!(!is_terminal_safe("a\u{feff}b"));
        assert!(!is_terminal_safe("a\u{e0041}b"));
    }

    #[test]
    fn representable_requires_a_non_empty_safe_path() {
        assert!(!is_representable(""));
        assert!(!is_representable("a\nb"));
        assert!(is_representable("a/b"));
    }
}
