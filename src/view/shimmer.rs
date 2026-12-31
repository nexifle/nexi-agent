//! Reusable, cross-terminal shimmer animation and braille spinner for short status labels.
//!
//! Callers truncate plain text before calling [`write_shimmer`]. Rendering is
//! purely deterministic from [`ShimmerFrame`] and never reads wall-clock time
//! or environment variables; callers sample [`ColorLevel::from_env`] at startup
//! and advance [`ShimmerClock`] in their event loop.

use std::fmt::Write;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Steady frame cadence aligned with the 50 ms input poll in the event loop.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(100);

/// Ten-frame braille spinner (1 display cell per frame).
pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Return the spinner frame for `tick`.
pub fn spinner(tick: u64) -> &'static str {
    SPINNER[(tick % SPINNER.len() as u64) as usize]
}

/// Half-width (in display columns) of the raised-cosine highlight band.
/// Chosen slightly below `3.0` so integer column distances avoid half-step
/// rounding ties and exercise every step of [`ACCENT_RAMP`].
const BAND_HALF_WIDTH: f32 = 2.8;
/// Entry/exit padding on each side of the label. At `dist = 2` (below
/// `BAND_HALF_WIDTH = 2.8`) intensity is ~0.19, so the highlight fades softly
/// off the right edge and immediately re-enters from the left with no dead
/// pause, while [`ACCENT_RAMP`] still rests on `ACCENT` for `dist >= 2`.
const WAVE_PAD: usize = 2;

/// Reset intensity and foreground only, preserving any surrounding background.
const FG_RESET: &str = "\x1b[22;39m";

/// `ACCENT`-anchored fallback ramp used whenever `TrueColor` palette RGB is
/// unavailable. Every entry begins with `\x1b[22;` so bold/dim bits never stack.
const ACCENT_RAMP: &[&str] = &[super::ACCENT, "\x1b[22;1;33m", "\x1b[22;1;93m"];

/// Rec. 601 integer luma scaled by 1,000 (range `0..=255_000`).
pub fn rgb_luminance([r, g, b]: [u8; 3]) -> u32 {
    299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)
}

/// Return `true` when `rgb` is lighter than the midpoint luminance threshold.
pub fn is_light_rgb(rgb: [u8; 3]) -> bool {
    rgb_luminance(rgb) > 128_000
}

/// Detected terminal color capability for shimmer rendering.
///
/// Defaults to [`ColorLevel::Ansi16`] without inspecting ambient environment
/// variables so renderers stay deterministic across environments and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorLevel {
    NoColor,
    #[default]
    Ansi16,
    Ansi256,
    TrueColor,
}

impl ColorLevel {
    /// Some modern VT hosts omit both TERM and COLORTERM.
    pub fn from_env() -> Self {
        let no_color = std::env::var_os("NO_COLOR");
        let no_color = no_color.filter(|value| !value.is_empty()).map(|_| "1");
        let term = std::env::var("TERM").ok();
        let colorterm = std::env::var("COLORTERM").ok();
        let modern_host = cfg!(windows) && term.is_none()
            || std::env::var_os("WT_SESSION").is_some()
            || std::env::var_os("TERMUX_VERSION").is_some();
        detect_color_level(no_color, term.as_deref(), colorterm.as_deref(), modern_host)
    }

    pub fn supports_tint(self) -> bool {
        matches!(self, Self::TrueColor | Self::Ansi256)
    }

    /// Return `true` when shimmer frames visually differ across ticks.
    pub fn is_animated(&self) -> bool {
        *self != Self::NoColor
    }
}

/// Pure terminal color-capability detector following standard precedence:
/// non-empty `NO_COLOR` or `TERM=dumb`, then truecolor, then 256-color, else 16-color.
pub fn detect_color_level(
    no_color: Option<&str>,
    term: Option<&str>,
    colorterm: Option<&str>,
    modern_host: bool,
) -> ColorLevel {
    if no_color.is_some_and(|value| !value.is_empty()) || term == Some("dumb") {
        return ColorLevel::NoColor;
    }
    if modern_host
        || colorterm.is_some_and(|value| {
            value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit")
        })
        || term.is_some_and(|value| value.ends_with("-direct") || value == "xterm-kitty")
    {
        return ColorLevel::TrueColor;
    }
    if term.is_some_and(|value| value.contains("256color")) {
        return ColorLevel::Ansi256;
    }
    ColorLevel::Ansi16
}

/// Palette configuration derived from terminal capability, background polarity
/// (`OSC 11`), and ANSI color 3 RGB (`OSC 4;3`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShimmerStyle {
    pub level: ColorLevel,
    pub light: bool,
    pub accent: Option<[u8; 3]>,
}

/// Deterministic input to [`write_shimmer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShimmerFrame {
    pub tick: u64,
    pub style: ShimmerStyle,
}

/// Monotonic rate limiter that advances shimmer ticks by at most one per
/// [`FRAME_INTERVAL`] so rapid input cannot accelerate the animation.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShimmerClock {
    tick: u64,
    last: Option<Instant>,
}

impl ShimmerClock {
    /// Record `now` on first call; return the next tick once [`FRAME_INTERVAL`] has elapsed.
    pub fn advance(&mut self, now: Instant) -> Option<u64> {
        match self.last {
            None => {
                self.last = Some(now);
                None
            }
            Some(previous) if now.saturating_duration_since(previous) >= FRAME_INTERVAL => {
                self.tick = self.tick.wrapping_add(1);
                self.last = Some(now);
                Some(self.tick)
            }
            Some(_) => None,
        }
    }

    /// Reset the clock so the next active animation starts cleanly from tick `0`.
    pub fn reset(&mut self) {
        self.tick = 0;
        self.last = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sgr {
    Accent(usize),
    Rgb([u8; 3]),
}

impl Sgr {
    fn write(self, out: &mut String) {
        match self {
            Self::Accent(index) => out.push_str(ACCENT_RAMP[index]),
            // Leading `22;` prevents inheriting bold/dim intensity from a caller.
            Self::Rgb([r, g, b]) => write!(out, "\x1b[22;38;2;{r};{g};{b}m").unwrap(),
        }
    }
}

fn quantize(t: f32, len: usize) -> usize {
    (t * (len - 1) as f32).round() as usize
}

fn lerp_rgb(base: [u8; 3], target: [u8; 3], t: f32) -> [u8; 3] {
    let lerp = |a: u8, b: u8| {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [
        lerp(base[0], target[0]),
        lerp(base[1], target[1]),
        lerp(base[2], target[2]),
    ]
}

fn scale_gamma(base: [u8; 3], gamma: f32, gain: f32) -> [u8; 3] {
    base.map(|v| {
        ((f32::from(v) / 255.0).powf(gamma) * gain * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8
    })
}

/// Choose a high-contrast, saturation-preserving shimmer peak RGB for `base`.
fn shimmer_target(base: [u8; 3], light: bool) -> [u8; 3] {
    let luma = rgb_luminance(base);
    if luma > 155_000 || (light && luma >= 75_000) {
        scale_gamma(base, 1.9, 0.65)
    } else if luma >= 20_000 {
        scale_gamma(base, 0.65, 1.25)
    } else {
        lerp_rgb(base, [255, 255, 255], 0.40)
    }
}

fn sample(style: ShimmerStyle, intensity: f32) -> Sgr {
    let t = intensity.clamp(0.0, 1.0);
    if t <= 0.0 {
        return Sgr::Accent(0);
    }
    match (style.level, style.accent) {
        (ColorLevel::TrueColor, Some(base)) => {
            let target = shimmer_target(base, style.light);
            let rgb = lerp_rgb(base, target, t);
            if rgb == base {
                Sgr::Accent(0)
            } else {
                Sgr::Rgb(rgb)
            }
        }
        (ColorLevel::Ansi16 | ColorLevel::Ansi256 | ColorLevel::TrueColor, _) => {
            Sgr::Accent(quantize(t, ACCENT_RAMP.len()))
        }
        (ColorLevel::NoColor, _) => unreachable!("NoColor returns before sampling"),
    }
}

/// Append `text` to `out` with an `ACCENT`-anchored shimmer wave for `frame`.
///
/// `text` must already be truncated to the desired display width (never slice
/// after inserting ANSI escapes). Resting graphemes always emit `ACCENT`
/// (`\x1b[22;33m`). Whitespace graphemes stay unstyled while still advancing
/// the display column. Emits no escapes for empty text or
/// [`ColorLevel::NoColor`], deduplicates adjacent identical SGR sequences, and
/// closes any active SGR with `\x1b[22;39m`.
pub fn write_shimmer(out: &mut String, text: &str, frame: ShimmerFrame) {
    if text.is_empty() {
        return;
    }
    if !frame.style.level.is_animated() {
        out.push_str(text);
        return;
    }
    let total_width = text
        .graphemes(true)
        .map(UnicodeWidthStr::width)
        .sum::<usize>()
        .max(1);
    let period = (total_width + 2 * WAVE_PAD) as u64;
    // Start tick 0 with the peak on column 0 while keeping smooth entry/exit
    // across `[-WAVE_PAD, total_width + WAVE_PAD]` on every wrap.
    let phase = ((frame.tick % period) + WAVE_PAD as u64) % period;
    let center = phase as f32 - WAVE_PAD as f32;

    let mut active: Option<Sgr> = None;
    let mut col = 0usize;
    for grapheme in text.graphemes(true) {
        let target = if grapheme.chars().all(char::is_whitespace) {
            None
        } else {
            let dist = (col as f32 - center).abs();
            let intensity = if dist >= BAND_HALF_WIDTH {
                0.0
            } else {
                0.5 * (1.0 + (std::f32::consts::PI * dist / BAND_HALF_WIDTH).cos())
            };
            Some(sample(frame.style, intensity))
        };
        if target != active {
            match target {
                Some(sgr) => sgr.write(out),
                None => out.push_str(FG_RESET),
            }
            active = target;
        }
        out.push_str(grapheme);
        col += grapheme.width();
    }
    if active.is_some() {
        out.push_str(FG_RESET);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::strip_ansi;

    const SAMPLE_ACCENT: [u8; 3] = [240, 198, 116];

    fn render(text: &str, tick: u64, style: ShimmerStyle) -> String {
        let mut out = String::new();
        write_shimmer(&mut out, text, ShimmerFrame { tick, style });
        out
    }

    fn sgr_runs(text: &str) -> Vec<&str> {
        let mut runs = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
                let start = i;
                i += 2;
                while i < bytes.len() && bytes[i] != b'm' {
                    i += 1;
                }
                if i < bytes.len() {
                    runs.push(&text[start..=i]);
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        runs
    }

    #[test]
    fn default_color_level_is_ansi16_and_spinner_cycles() {
        assert_eq!(ColorLevel::default(), ColorLevel::Ansi16);
        assert!(!ColorLevel::NoColor.is_animated());
        assert!(ColorLevel::Ansi16.is_animated());
        assert!(ColorLevel::Ansi256.is_animated());
        assert!(ColorLevel::TrueColor.is_animated());

        let expected = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        for (tick, glyph) in expected.into_iter().enumerate() {
            assert_eq!(spinner(tick as u64), glyph);
            assert_eq!(glyph.width(), 1, "{glyph:?}");
        }
        assert_eq!(spinner(10), "⠋");
        assert_eq!(spinner(u64::MAX), "⠴");
    }

    #[test]
    fn luminance_helper_matches_expected_threshold() {
        assert_eq!(rgb_luminance([0, 0, 0]), 0);
        assert_eq!(rgb_luminance([255, 255, 255]), 255_000);
        assert!(!is_light_rgb([128, 128, 128]));
        assert!(is_light_rgb([129, 129, 129]));
    }

    #[test]
    fn detect_color_level_respects_precedence() {
        assert_eq!(
            detect_color_level(None, None, None, true),
            ColorLevel::TrueColor
        );
        assert_eq!(
            detect_color_level(None, Some("xterm-256color"), None, true),
            ColorLevel::TrueColor
        );
        assert_eq!(
            detect_color_level(Some("1"), None, None, true),
            ColorLevel::NoColor
        );
        assert_eq!(
            detect_color_level(None, Some("dumb"), None, true),
            ColorLevel::NoColor
        );
        let cases = [
            (
                Some("1"),
                Some("xterm-kitty"),
                Some("truecolor"),
                ColorLevel::NoColor,
            ),
            (Some("0"), Some("xterm-256color"), None, ColorLevel::NoColor),
            (Some(""), Some("xterm-256color"), None, ColorLevel::Ansi256),
            (None, Some("dumb"), Some("truecolor"), ColorLevel::NoColor),
            (
                None,
                Some("xterm"),
                Some("truecolor"),
                ColorLevel::TrueColor,
            ),
            (
                None,
                Some("xterm"),
                Some("TRUECOLOR"),
                ColorLevel::TrueColor,
            ),
            (None, Some("xterm"), Some("24bit"), ColorLevel::TrueColor),
            (None, Some("xterm"), Some("24BiT"), ColorLevel::TrueColor),
            (None, Some("xterm-direct"), None, ColorLevel::TrueColor),
            (None, Some("tmux-direct"), None, ColorLevel::TrueColor),
            (None, Some("xterm-kitty"), None, ColorLevel::TrueColor),
            (None, Some("xterm-256color"), None, ColorLevel::Ansi256),
            (None, Some("tmux-256color"), None, ColorLevel::Ansi256),
            (None, Some("screen-256color-bce"), None, ColorLevel::Ansi256),
            (None, Some("xterm"), Some("unknown"), ColorLevel::Ansi16),
            (None, Some("linux"), None, ColorLevel::Ansi16),
            (None, None, None, ColorLevel::Ansi16),
        ];
        for (no_color, term, colorterm, expected) in cases {
            assert_eq!(
                detect_color_level(no_color, term, colorterm, false),
                expected,
                "no_color={no_color:?} term={term:?} colorterm={colorterm:?}"
            );
        }
    }

    #[test]
    fn empty_and_whitespace_only_emit_no_escapes() {
        for level in [
            ColorLevel::NoColor,
            ColorLevel::Ansi16,
            ColorLevel::Ansi256,
            ColorLevel::TrueColor,
        ] {
            for light in [false, true] {
                for accent in [None, Some(SAMPLE_ACCENT)] {
                    let style = ShimmerStyle {
                        level,
                        light,
                        accent,
                    };
                    assert_eq!(render("", 0, style), "");
                    assert_eq!(render("   ", 0, style), "   ");
                }
            }
        }
    }

    #[test]
    fn no_color_is_plain_and_static_across_ticks() {
        let a = render(
            "Waiting for",
            0,
            ShimmerStyle {
                level: ColorLevel::NoColor,
                light: false,
                accent: Some(SAMPLE_ACCENT),
            },
        );
        let b = render(
            "Waiting for",
            5,
            ShimmerStyle {
                level: ColorLevel::NoColor,
                light: true,
                accent: Some(SAMPLE_ACCENT),
            },
        );
        assert_eq!(a, "Waiting for");
        assert_eq!(a, b);
    }

    #[test]
    fn fallback_levels_use_accent_ramp_without_dim_or_indexed_colors() {
        for level in [
            ColorLevel::Ansi16,
            ColorLevel::Ansi256,
            ColorLevel::TrueColor,
        ] {
            for light in [false, true] {
                let style = ShimmerStyle {
                    level,
                    light,
                    accent: None,
                };
                let t0 = render("Reading", 0, style);
                let t3 = render("Reading", 3, style);
                assert_ne!(t0, t3, "{level:?} light={light}");
                assert!(t0.contains("\x1b[22;1;93m"), "{t0:?}");
                assert!(t0.contains("\x1b[22;1;33m"), "{t0:?}");
                assert!(t0.contains(super::super::ACCENT), "{t0:?}");
                assert!(!t0.contains("38;2;"), "{t0:?}");
                assert!(!t0.contains("38;5;"), "{t0:?}");
                assert!(!t0.contains(";2;"), "{t0:?}");
                assert!(!t0.contains("\x1b[2;"), "{t0:?}");
                assert!(!t0.contains("48;"), "{t0:?}");
                assert!(!t0.contains("\x1b[0m"), "{t0:?}");
                assert!(t0.ends_with(FG_RESET), "{t0:?}");
                assert_eq!(strip_ansi(&t0), "Reading");
                let runs = sgr_runs(&t0);
                assert!(runs.windows(2).all(|w| w[0] != w[1]), "{runs:?}");
                assert!(
                    runs.iter().all(|sgr| sgr.starts_with("\x1b[22;")),
                    "{runs:?}"
                );
                // Out-of-band characters (`dist >= 2` on ACCENT_RAMP) rest on exact ACCENT,
                // and the 7-column label wraps cleanly after `7 + 2 * WAVE_PAD` ticks.
                assert!(
                    t0.ends_with(&format!("{}ading{FG_RESET}", super::super::ACCENT)),
                    "{t0:?}"
                );
                assert_eq!(render("Reading", 7 + 2 * WAVE_PAD as u64, style), t0);
            }
        }
        // Width-2 graphemes step directly between peak and rest; every SGR starts with \x1b[22;.
        let wide = render("界界", 0, ShimmerStyle::default());
        assert_eq!(
            wide,
            format!("\x1b[22;1;93m界{}界{FG_RESET}", super::super::ACCENT)
        );
    }

    #[test]
    fn truecolor_with_accent_uses_saturation_preserving_targets() {
        let chroma = |[r, g, b]: [u8; 3]| r.max(g).max(b) - r.min(g).min(b);
        let dark = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some(SAMPLE_ACCENT),
        };
        let dark_t0 = render("Reading", 0, dark);
        let dark_t3 = render("Reading", 3, dark);
        assert_ne!(dark_t0, dark_t3);
        // Out-of-band characters at tick 0 rest on exact ACCENT.
        assert!(
            dark_t0.ends_with(&format!("{}ding{FG_RESET}", super::super::ACCENT)),
            "{dark_t0:?}"
        );
        // The cycle wraps promptly with no completely dead all-ACCENT tick.
        let period = 7 + 2 * WAVE_PAD as u64;
        let all_accent = format!("{}Reading{FG_RESET}", super::super::ACCENT);
        assert_eq!(render("Reading", period, dark), dark_t0);
        for tick in 0..period {
            assert_ne!(
                render("Reading", tick, dark),
                all_accent,
                "tick={tick} should stay softly animated"
            );
        }
        // Bright dark-bg accent [240, 198, 116] dips into a richer, darker amber [148, 102, 37].
        let bright_peak = shimmer_target(SAMPLE_ACCENT, false);
        assert_eq!(bright_peak, [148, 102, 37]);
        assert!(chroma(bright_peak) >= 100, "{bright_peak:?}");
        assert!(rgb_luminance(bright_peak) < rgb_luminance(SAMPLE_ACCENT));
        assert!(
            dark_t0.starts_with("\x1b[22;38;2;148;102;37mR"),
            "{dark_t0:?}"
        );
        assert!(dark_t0.contains(super::super::ACCENT), "{dark_t0:?}");
        assert!(
            sgr_runs(&dark_t0)
                .into_iter()
                .all(|sgr| sgr.starts_with("\x1b[22;")),
            "{dark_t0:?}"
        );

        // Near-white accent on dark bg shifts down cleanly without clipping white.
        assert_eq!(shimmer_target([250, 250, 250], false), [160, 160, 160]);

        // Darker dark-bg accent (Solarized Dark) brightens while keeping saturation.
        let solarized = [181, 137, 0];
        let solarized_dark = shimmer_target(solarized, false);
        assert_eq!(solarized_dark, [255, 213, 0]);
        assert!(rgb_luminance(solarized_dark) > rgb_luminance(solarized));
        assert_eq!(
            render(
                "X",
                0,
                ShimmerStyle {
                    level: ColorLevel::TrueColor,
                    light: false,
                    accent: Some(solarized),
                },
            ),
            "\x1b[22;38;2;255;213;0mX\x1b[22;39m"
        );

        // Light-bg accent darkens when readable (luma >= 75_000).
        let solarized_light = shimmer_target(solarized, true);
        assert!(rgb_luminance(solarized_light) < rgb_luminance(solarized));

        // Very-dark light-bg accent (20_000 <= luma < 75_000) brightens.
        let very_dark = [40, 35, 20];
        let very_dark_light = shimmer_target(very_dark, true);
        assert!(rgb_luminance(very_dark_light) > rgb_luminance(very_dark));

        // Pure black is guarded against 0.0.powf(...) staying 0.
        let black_peak = shimmer_target([0, 0, 0], false);
        assert_eq!(black_peak, [102, 102, 102]);
        assert_eq!(shimmer_target([0, 0, 0], true), [102, 102, 102]);

        // Ansi256 ignores accent RGB and remains ACCENT-anchored.
        let ansi256 = render(
            "Reading",
            0,
            ShimmerStyle {
                level: ColorLevel::Ansi256,
                light: false,
                accent: Some(SAMPLE_ACCENT),
            },
        );
        assert!(!ansi256.contains("38;2;") && !ansi256.contains("38;5;"));
    }

    #[test]
    fn preserves_unicode_graphemes_whitespace_and_max_tick() {
        let style = ShimmerStyle {
            level: ColorLevel::TrueColor,
            light: false,
            accent: Some(SAMPLE_ACCENT),
        };
        for sample in ["Reading", "Waiting for", "Cafe\u{0301}", "読込中", "a 🚀 b"] {
            let out = render(sample, 2, style);
            assert_eq!(strip_ansi(&out), sample);
            assert!(out.ends_with(FG_RESET));
        }
        // Combining sequence stays intact (no escape injected between 'e' and '\u{0301}').
        let combined = render("Cafe\u{0301}", 3, style);
        assert!(combined.contains("e\u{0301}"), "{combined:?}");
        // Whitespace in "Waiting for" is preceded by FG_RESET rather than a highlight.
        let waiting = render("Waiting for", 7, style);
        assert!(
            waiting.contains(&format!("{FG_RESET} \x1b[22;38;2;")),
            "{waiting:?}"
        );
        // Wide grapheme advances column by 2, so the second wide char shifts from the first.
        let wide_t0 = render("界界", 0, style);
        let wide_t2 = render("界界", 2, style);
        assert_ne!(wide_t0, wide_t2);
        assert_eq!(sgr_runs(&wide_t0).len(), 3, "{wide_t0:?}");

        let max = render("Reading", u64::MAX, style);
        assert_eq!(strip_ansi(&max), "Reading");
    }

    #[test]
    fn clock_rate_limits_and_resets() {
        let mut clock = ShimmerClock::default();
        let t0 = Instant::now();
        assert_eq!(clock.advance(t0), None);
        assert_eq!(clock.advance(t0 + Duration::from_millis(10)), None);
        assert_eq!(clock.advance(t0 + Duration::from_millis(99)), None);
        assert_eq!(clock.advance(t0 + FRAME_INTERVAL), Some(1));
        assert_eq!(
            clock.advance(t0 + FRAME_INTERVAL + Duration::from_millis(50)),
            None
        );
        assert_eq!(clock.advance(t0 + FRAME_INTERVAL * 2), Some(2));
        // A long stall advances by a single frame rather than jumping ticks.
        assert_eq!(clock.advance(t0 + FRAME_INTERVAL * 10), Some(3));
        clock.reset();
        assert_eq!(clock.advance(t0 + FRAME_INTERVAL * 10), None);
        assert_eq!(clock.advance(t0 + FRAME_INTERVAL * 11), Some(1));
    }
}
