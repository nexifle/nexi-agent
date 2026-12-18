// The Nexifle Labs mark, rasterized offline at twice as many columns as rows.
// Each cell uses a space, dot, or colon according to its area covered by the SVG.

const LARGE: &[&str] = &[
    "   .:.                      .:.   ",
    " .:::::.                   .::::. ",
    ":::::::::.              .. .::::::",
    ":::::::::::.          .::. .::::::",
    ":::::::::::::.      .::::. .::::::",
    ":::::::::::::::.   .:::::. .::::::",
    "::::::. .::::::::.   .:::. .::::::",
    "::::::.   .::::::::..  .   .::::::",
    "::::::.     .:::::::::.    .::::::",
    "::::::.  ...  .:::::::::.  .::::::",
    "::::::. .::::.  .:::::::::..::::::",
    "::::::. .::::::   .:::::::::::::::",
    "::::::. .::::.      .:::::::::::::",
    "::::::. .::.          .:::::::::::",
    "::::::. ..              .:::::::::",
    " .::::.                   .:::::. ",
    "   .:.                      .:.   ",
];

const MEDIUM: &[&str] = &[
    "  .:.                .:.  ",
    ".:::::.              ::::.",
    "::::::::.        .:. :::::",
    "::::::::::.    .:::. :::::",
    ":::::.::::::.  .:::. :::::",
    ":::::  .::::::.  ..  :::::",
    ":::::    .::::::.    :::::",
    ":::::  .:. .::::::.  :::::",
    "::::: .::::. .::::::.:::::",
    "::::: .:::.    .::::::::::",
    "::::: .:.        .::::::::",
    ".::::              .:::::.",
    "  .:.                .:.  ",
];

const SMALL: &[&str] = &[
    " .:.          .:. ",
    ":::::.      ...:::",
    ":::::::.  .::..:::",
    ":::..::::. .:..:::",
    ":::.  .::::.  .:::",
    ":::..:...::::..:::",
    ":::..::.  .:::::::",
    ":::...      .:::::",
    " .:           .:. ",
];

pub(super) fn rows(width: usize, height: usize) -> &'static [&'static str] {
    // Leave two columns and one row clear on each side.
    [LARGE, MEDIUM, SMALL]
        .into_iter()
        .find(|logo| width >= logo[0].len() + 4 && height >= logo.len() + 2)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_largest_logo_with_space_around_it() {
        assert_eq!(rows(38, 19), LARGE);
        assert_eq!(rows(37, 19), MEDIUM);
        assert_eq!(rows(38, 18), MEDIUM);
        assert_eq!(rows(30, 15), MEDIUM);
        assert_eq!(rows(29, 15), SMALL);
        assert_eq!(rows(30, 14), SMALL);
        assert_eq!(rows(22, 11), SMALL);
        assert!(rows(21, 11).is_empty());
        assert!(rows(22, 10).is_empty());
        assert!(rows(0, 0).is_empty());
    }

    #[test]
    fn each_logo_has_equal_width_ascii_rows() {
        for logo in [LARGE, MEDIUM, SMALL] {
            for row in logo {
                assert_eq!(row.len(), logo.len() * 2);
                assert!(row.bytes().all(|glyph| matches!(glyph, b' ' | b'.' | b':')));
            }
        }
    }
}
