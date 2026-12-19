//! Unicode 17.0 simple case folding, ported from fx's
//! `src/core/workspace/unicode_simple_fold.zig`
//! (https://github.com/vercel-labs/fx, commit
//! e3712e71ca95c9757da7adefd3fdf3d80b257342, Copyright 2025 Vercel, Inc.,
//! Apache License 2.0), which generated its table from the C + S mappings in
//! <https://www.unicode.org/Public/17.0.0/ucd/CaseFolding.txt>.
//! Changes: translated from Zig to Rust and regenerated as a static table.
//!
//! Unicode data is used under <https://www.unicode.org/license.txt>.
//! Full multi-codepoint mappings, Turkic mappings and normalization are
//! intentionally outside this module's contract, exactly as upstream.

/// `(first, last, delta, step_two)`: every code point in `first..=last` whose
/// distance from `first` is a multiple of the step folds by adding `delta`.
const COMPACT_MAPPINGS: [(u32, u32, i32, bool); 230] = [
    (0x00B5, 0x00B5, 775, false),
    (0x00C0, 0x00D6, 32, false),
    (0x00D8, 0x00DE, 32, false),
    (0x0100, 0x012E, 1, true),
    (0x0132, 0x0136, 1, true),
    (0x0139, 0x0147, 1, true),
    (0x014A, 0x0176, 1, true),
    (0x0178, 0x0178, -121, false),
    (0x0179, 0x017D, 1, true),
    (0x017F, 0x017F, -268, false),
    (0x0181, 0x0181, 210, false),
    (0x0182, 0x0182, 1, false),
    (0x0184, 0x0184, 1, false),
    (0x0186, 0x0186, 206, false),
    (0x0187, 0x0187, 1, false),
    (0x0189, 0x0189, 205, false),
    (0x018A, 0x018A, 205, false),
    (0x018B, 0x018B, 1, false),
    (0x018E, 0x018E, 79, false),
    (0x018F, 0x018F, 202, false),
    (0x0190, 0x0190, 203, false),
    (0x0191, 0x0191, 1, false),
    (0x0193, 0x0193, 205, false),
    (0x0194, 0x0194, 207, false),
    (0x0196, 0x0196, 211, false),
    (0x0197, 0x0197, 209, false),
    (0x0198, 0x0198, 1, false),
    (0x019C, 0x019C, 211, false),
    (0x019D, 0x019D, 213, false),
    (0x019F, 0x019F, 214, false),
    (0x01A0, 0x01A4, 1, true),
    (0x01A6, 0x01A6, 218, false),
    (0x01A7, 0x01A7, 1, false),
    (0x01A9, 0x01A9, 218, false),
    (0x01AC, 0x01AC, 1, false),
    (0x01AE, 0x01AE, 218, false),
    (0x01AF, 0x01AF, 1, false),
    (0x01B1, 0x01B1, 217, false),
    (0x01B2, 0x01B2, 217, false),
    (0x01B3, 0x01B3, 1, false),
    (0x01B5, 0x01B5, 1, false),
    (0x01B7, 0x01B7, 219, false),
    (0x01B8, 0x01B8, 1, false),
    (0x01BC, 0x01BC, 1, false),
    (0x01C4, 0x01C4, 2, false),
    (0x01C5, 0x01C5, 1, false),
    (0x01C7, 0x01C7, 2, false),
    (0x01C8, 0x01C8, 1, false),
    (0x01CA, 0x01CA, 2, false),
    (0x01CB, 0x01DB, 1, true),
    (0x01DE, 0x01EE, 1, true),
    (0x01F1, 0x01F1, 2, false),
    (0x01F2, 0x01F2, 1, false),
    (0x01F4, 0x01F4, 1, false),
    (0x01F6, 0x01F6, -97, false),
    (0x01F7, 0x01F7, -56, false),
    (0x01F8, 0x021E, 1, true),
    (0x0220, 0x0220, -130, false),
    (0x0222, 0x0232, 1, true),
    (0x023A, 0x023A, 10795, false),
    (0x023B, 0x023B, 1, false),
    (0x023D, 0x023D, -163, false),
    (0x023E, 0x023E, 10792, false),
    (0x0241, 0x0241, 1, false),
    (0x0243, 0x0243, -195, false),
    (0x0244, 0x0244, 69, false),
    (0x0245, 0x0245, 71, false),
    (0x0246, 0x024E, 1, true),
    (0x0345, 0x0345, 116, false),
    (0x0370, 0x0370, 1, false),
    (0x0372, 0x0372, 1, false),
    (0x0376, 0x0376, 1, false),
    (0x037F, 0x037F, 116, false),
    (0x0386, 0x0386, 38, false),
    (0x0388, 0x038A, 37, false),
    (0x038C, 0x038C, 64, false),
    (0x038E, 0x038E, 63, false),
    (0x038F, 0x038F, 63, false),
    (0x0391, 0x03A1, 32, false),
    (0x03A3, 0x03AB, 32, false),
    (0x03C2, 0x03C2, 1, false),
    (0x03CF, 0x03CF, 8, false),
    (0x03D0, 0x03D0, -30, false),
    (0x03D1, 0x03D1, -25, false),
    (0x03D5, 0x03D5, -15, false),
    (0x03D6, 0x03D6, -22, false),
    (0x03D8, 0x03EE, 1, true),
    (0x03F0, 0x03F0, -54, false),
    (0x03F1, 0x03F1, -48, false),
    (0x03F4, 0x03F4, -60, false),
    (0x03F5, 0x03F5, -64, false),
    (0x03F7, 0x03F7, 1, false),
    (0x03F9, 0x03F9, -7, false),
    (0x03FA, 0x03FA, 1, false),
    (0x03FD, 0x03FF, -130, false),
    (0x0400, 0x040F, 80, false),
    (0x0410, 0x042F, 32, false),
    (0x0460, 0x0480, 1, true),
    (0x048A, 0x04BE, 1, true),
    (0x04C0, 0x04C0, 15, false),
    (0x04C1, 0x04CD, 1, true),
    (0x04D0, 0x052E, 1, true),
    (0x0531, 0x0556, 48, false),
    (0x10A0, 0x10C5, 7264, false),
    (0x10C7, 0x10C7, 7264, false),
    (0x10CD, 0x10CD, 7264, false),
    (0x13F8, 0x13FD, -8, false),
    (0x1C80, 0x1C80, -6222, false),
    (0x1C81, 0x1C81, -6221, false),
    (0x1C82, 0x1C82, -6212, false),
    (0x1C83, 0x1C83, -6210, false),
    (0x1C84, 0x1C84, -6210, false),
    (0x1C85, 0x1C85, -6211, false),
    (0x1C86, 0x1C86, -6204, false),
    (0x1C87, 0x1C87, -6180, false),
    (0x1C88, 0x1C88, 35267, false),
    (0x1C89, 0x1C89, 1, false),
    (0x1C90, 0x1CBA, -3008, false),
    (0x1CBD, 0x1CBF, -3008, false),
    (0x1E00, 0x1E94, 1, true),
    (0x1E9B, 0x1E9B, -58, false),
    (0x1E9E, 0x1E9E, -7615, false),
    (0x1EA0, 0x1EFE, 1, true),
    (0x1F08, 0x1F0F, -8, false),
    (0x1F18, 0x1F1D, -8, false),
    (0x1F28, 0x1F2F, -8, false),
    (0x1F38, 0x1F3F, -8, false),
    (0x1F48, 0x1F4D, -8, false),
    (0x1F59, 0x1F5F, -8, true),
    (0x1F68, 0x1F6F, -8, false),
    (0x1F88, 0x1F8F, -8, false),
    (0x1F98, 0x1F9F, -8, false),
    (0x1FA8, 0x1FAF, -8, false),
    (0x1FB8, 0x1FB8, -8, false),
    (0x1FB9, 0x1FB9, -8, false),
    (0x1FBA, 0x1FBA, -74, false),
    (0x1FBB, 0x1FBB, -74, false),
    (0x1FBC, 0x1FBC, -9, false),
    (0x1FBE, 0x1FBE, -7173, false),
    (0x1FC8, 0x1FCB, -86, false),
    (0x1FCC, 0x1FCC, -9, false),
    (0x1FD3, 0x1FD3, -7235, false),
    (0x1FD8, 0x1FD8, -8, false),
    (0x1FD9, 0x1FD9, -8, false),
    (0x1FDA, 0x1FDA, -100, false),
    (0x1FDB, 0x1FDB, -100, false),
    (0x1FE3, 0x1FE3, -7219, false),
    (0x1FE8, 0x1FE8, -8, false),
    (0x1FE9, 0x1FE9, -8, false),
    (0x1FEA, 0x1FEA, -112, false),
    (0x1FEB, 0x1FEB, -112, false),
    (0x1FEC, 0x1FEC, -7, false),
    (0x1FF8, 0x1FF8, -128, false),
    (0x1FF9, 0x1FF9, -128, false),
    (0x1FFA, 0x1FFA, -126, false),
    (0x1FFB, 0x1FFB, -126, false),
    (0x1FFC, 0x1FFC, -9, false),
    (0x2126, 0x2126, -7517, false),
    (0x212A, 0x212A, -8383, false),
    (0x212B, 0x212B, -8262, false),
    (0x2132, 0x2132, 28, false),
    (0x2160, 0x216F, 16, false),
    (0x2183, 0x2183, 1, false),
    (0x24B6, 0x24CF, 26, false),
    (0x2C00, 0x2C2F, 48, false),
    (0x2C60, 0x2C60, 1, false),
    (0x2C62, 0x2C62, -10743, false),
    (0x2C63, 0x2C63, -3814, false),
    (0x2C64, 0x2C64, -10727, false),
    (0x2C67, 0x2C6B, 1, true),
    (0x2C6D, 0x2C6D, -10780, false),
    (0x2C6E, 0x2C6E, -10749, false),
    (0x2C6F, 0x2C6F, -10783, false),
    (0x2C70, 0x2C70, -10782, false),
    (0x2C72, 0x2C72, 1, false),
    (0x2C75, 0x2C75, 1, false),
    (0x2C7E, 0x2C7E, -10815, false),
    (0x2C7F, 0x2C7F, -10815, false),
    (0x2C80, 0x2CE2, 1, true),
    (0x2CEB, 0x2CEB, 1, false),
    (0x2CED, 0x2CED, 1, false),
    (0x2CF2, 0x2CF2, 1, false),
    (0xA640, 0xA66C, 1, true),
    (0xA680, 0xA69A, 1, true),
    (0xA722, 0xA72E, 1, true),
    (0xA732, 0xA76E, 1, true),
    (0xA779, 0xA779, 1, false),
    (0xA77B, 0xA77B, 1, false),
    (0xA77D, 0xA77D, -35332, false),
    (0xA77E, 0xA786, 1, true),
    (0xA78B, 0xA78B, 1, false),
    (0xA78D, 0xA78D, -42280, false),
    (0xA790, 0xA790, 1, false),
    (0xA792, 0xA792, 1, false),
    (0xA796, 0xA7A8, 1, true),
    (0xA7AA, 0xA7AA, -42308, false),
    (0xA7AB, 0xA7AB, -42319, false),
    (0xA7AC, 0xA7AC, -42315, false),
    (0xA7AD, 0xA7AD, -42305, false),
    (0xA7AE, 0xA7AE, -42308, false),
    (0xA7B0, 0xA7B0, -42258, false),
    (0xA7B1, 0xA7B1, -42282, false),
    (0xA7B2, 0xA7B2, -42261, false),
    (0xA7B3, 0xA7B3, 928, false),
    (0xA7B4, 0xA7C2, 1, true),
    (0xA7C4, 0xA7C4, -48, false),
    (0xA7C5, 0xA7C5, -42307, false),
    (0xA7C6, 0xA7C6, -35384, false),
    (0xA7C7, 0xA7C7, 1, false),
    (0xA7C9, 0xA7C9, 1, false),
    (0xA7CB, 0xA7CB, -42343, false),
    (0xA7CC, 0xA7DA, 1, true),
    (0xA7DC, 0xA7DC, -42561, false),
    (0xA7F5, 0xA7F5, 1, false),
    (0xAB70, 0xABBF, -38864, false),
    (0xFB05, 0xFB05, 1, false),
    (0xFF21, 0xFF3A, 32, false),
    (0x10400, 0x10427, 40, false),
    (0x104B0, 0x104D3, 40, false),
    (0x10570, 0x1057A, 39, false),
    (0x1057C, 0x1058A, 39, false),
    (0x1058C, 0x10592, 39, false),
    (0x10594, 0x10594, 39, false),
    (0x10595, 0x10595, 39, false),
    (0x10C80, 0x10CB2, 64, false),
    (0x10D50, 0x10D65, 32, false),
    (0x118A0, 0x118BF, 32, false),
    (0x16E40, 0x16E5F, 32, false),
    (0x16EA0, 0x16EB8, 27, false),
    (0x1E900, 0x1E921, 34, false),
];

/// The Unicode 17.0 simple case fold of `c`. Characters without a mapping
/// fold to themselves.
pub fn fold(c: char) -> char {
    let codepoint = c as u32;
    if codepoint < 0x80 {
        return if c.is_ascii_uppercase() {
            (codepoint + ('a' as u32 - 'A' as u32)) as u8 as char
        } else {
            c
        };
    }
    let mut low = 0usize;
    let mut high = COMPACT_MAPPINGS.len();
    while low < high {
        let mid = low + (high - low) / 2;
        if codepoint < COMPACT_MAPPINGS[mid].0 {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    if low == 0 {
        return c;
    }
    let (first, last, delta, step_two) = COMPACT_MAPPINGS[low - 1];
    if codepoint > last {
        return c;
    }
    let step = if step_two { 2 } else { 1 };
    if !(codepoint - first).is_multiple_of(step) {
        return c;
    }
    char::from_u32((codepoint as i64 + delta as i64) as u32).unwrap_or(c)
}

/// The only non-ASCII characters whose simple case fold is ASCII: the long s
/// (U+017F, to `s`) and the Kelvin sign (U+212A, to `k`).
pub fn is_ascii_folding_scalar(c: char) -> bool {
    c == '\u{17F}' || c == '\u{212A}'
}

#[cfg(test)]
mod tests {
    use super::{fold, is_ascii_folding_scalar};

    #[test]
    fn ascii_letters_fold_and_others_stay() {
        assert_eq!(fold('A'), 'a');
        assert_eq!(fold('Z'), 'z');
        assert_eq!(fold('a'), 'a');
        assert_eq!(fold('0'), '0');
        assert_eq!(fold('/'), '/');
    }

    #[test]
    fn simple_fold_covers_representative_c_and_s_mappings() {
        assert_eq!(fold('\u{00C4}'), '\u{00E4}');
        assert_eq!(fold('\u{03A3}'), '\u{03C3}');
        assert_eq!(fold('\u{03C2}'), '\u{03C3}');
        assert_eq!(fold('\u{212A}'), 'k');
        assert_eq!(fold('\u{017F}'), 's');
    }

    #[test]
    fn simple_fold_excludes_full_and_turkic_mappings() {
        // Sharp s and dotted capital I have no simple fold.
        assert_eq!(fold('\u{00DF}'), '\u{00DF}');
        assert_eq!(fold('\u{0130}'), '\u{0130}');
    }

    #[test]
    fn identity_on_unmapped_code_points_and_fold_is_idempotent() {
        for c in ['\u{4E00}', '\u{1F600}', '\u{0301}', '\u{00B5}', '\u{1E9E}'] {
            let folded = fold(c);
            assert_eq!(fold(folded), folded, "fold must be idempotent for {c:?}");
        }
    }

    #[test]
    fn ascii_folding_scalars_are_only_the_long_s_and_kelvin_sign() {
        assert!(is_ascii_folding_scalar('\u{017F}'));
        assert!(is_ascii_folding_scalar('\u{212A}'));
        assert!(!is_ascii_folding_scalar('s'));
        assert!(!is_ascii_folding_scalar('\u{00DF}'));
    }
}
