//! Behaviour tests for the `/provider` wizard core (behaviour B2).
//!
//! The tests drive the wizard exactly like the host does: raw terminal bytes
//! into [`Wizard::input`] and readable frames out of [`Wizard::lines`]. Styling
//! is stripped before assertions so no test depends on SGR colour codes.
//!
//! The six `root_*` / `esc_closes_*` / `enter_pushes_*` / `lines_are_*` tests at
//! the bottom of this file predate the behaviour tests: they were carried over
//! verbatim from the inline `mod tests` block in `mod.rs` when this file was
//! created, so no coverage was lost.

use super::*;
use crate::llm::Api;
use std::collections::BTreeMap;

/// Strip SGR sequences so assertions can look at readable text.
fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
        } else {
            out.push(character);
        }
    }
    out
}

fn provider() -> crate::config::Provider {
    crate::config::Provider {
        name: None,
        api: Api::ChatCompletions,
        base_url: "https://example.com/v1".to_owned(),
        api_key: None,
        api_key_env: None,
        models: vec![],
        headers: BTreeMap::new(),
        settings: BTreeMap::new(),
    }
}

fn config(providers: usize) -> Config {
    let mut config = Config::default();
    for index in 0..providers {
        config
            .providers
            .insert(format!("provider-{index}"), provider());
    }
    config
}

fn wizard(providers: usize) -> Wizard {
    Wizard::new(config(providers), PathBuf::from("/tmp/config.toml"))
}

/// Provider set where every provider carries a fake inline secret.
fn secret_config() -> Config {
    let mut config = Config::default();
    config.providers.insert(
        "openrouter".to_owned(),
        crate::config::Provider {
            name: Some("OpenRouter".to_owned()),
            api: Api::ChatCompletions,
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            api_key: Some("sk-test-123".to_owned()),
            api_key_env: None,
            models: vec!["openai/gpt-4.1".to_owned()],
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        },
    );
    config
}

/// Readable action rows of the root menu, at an arbitrary width.
fn rows_at(wizard: &Wizard, width: usize) -> Vec<String> {
    wizard
        .lines(width)
        .iter()
        .skip(2)
        .take_while(|line| !line.is_empty())
        .map(|line| plain(line).trim_end().to_owned())
        .collect()
}

/// Index of the row carrying the single `›` marker.
fn selected(wizard: &Wizard) -> usize {
    rows_at(wizard, 80)
        .iter()
        .position(|row| row.contains('›'))
        .expect("exactly one row is marked in the root menu")
}

/// Whole frame as one readable string.
fn frame(wizard: &Wizard, width: usize) -> String {
    plain(&wizard.lines(width).concat())
}

fn feed(wizard: &mut Wizard, bytes: &[u8]) {
    assert!(wizard.input(bytes), "wizard must stay open for {bytes:?}");
}

/// Feed one sequence split over two reads (the way a pty can deliver it).
fn feed_split(wizard: &mut Wizard, first: &[u8], second: &[u8]) {
    assert!(wizard.input(first), "prefix {first:?} must not close");
    assert!(wizard.input(second), "suffix {second:?} must not close");
}

// ---------------------------------------------------------------------------
// 1. Root menu render at width 80
// ---------------------------------------------------------------------------

#[test]
fn root_render_shows_sample_strings_and_one_marker() {
    let wizard = wizard(3);
    let text = frame(&wizard, 80);

    for needle in [
        "Providers",
        "Add provider",
        "Manage provider",
        "Delete provider",
        "↑↓ select    enter continue    esc close",
    ] {
        assert!(
            text.contains(needle),
            "missing {needle:?} in frame {text:?}"
        );
    }
    assert_eq!(
        text.matches('›').count(),
        1,
        "exactly one selection marker in frame {text:?}"
    );

    // Provider count stays closely paired next to the label,
    // even on wide terminals.
    let lines = wizard.lines(80);
    let manage = lines
        .iter()
        .find(|line| plain(line).contains("Manage provider"))
        .expect("manage row is rendered");
    let manage = plain(manage);
    assert_eq!(
        manage, "    Manage provider (3)",
        "manage row carries the provider count close to the label: {manage:?}"
    );
    assert_eq!(
        plain(&wizard.lines(200)[3]),
        manage,
        "wide terminal keeps the count close to the label"
    );
    assert_eq!(wizard.breadcrumb(), "Providers");
    assert_eq!(wizard.hints(), "↑↓ select    enter continue    esc close");
}

// ---------------------------------------------------------------------------
// 2. No providers configured
// ---------------------------------------------------------------------------

#[test]
fn empty_provider_set_only_offers_add_and_still_navigates() {
    let mut wizard = wizard(0);
    assert_eq!(rows_at(&wizard, 80), vec!["  › Add provider".to_owned()]);
    let text = frame(&wizard, 80);
    assert!(!text.contains("Manage provider"));
    assert!(!text.contains("Delete provider"));

    // Up/Down wrap onto the single item and never move the marker.
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 0, "down on a single item stays put");
    feed(&mut wizard, b"\x1b[A");
    assert_eq!(selected(&wizard), 0, "up on a single item stays put");
    feed(&mut wizard, b"\x1b[F");
    assert_eq!(selected(&wizard), 0, "end on a single item stays put");
    feed(&mut wizard, b"\x1b[6~");
    assert_eq!(selected(&wizard), 0, "page down on a single item stays put");
    assert_eq!(rows_at(&wizard, 80).len(), 1);
}

// ---------------------------------------------------------------------------
// 3. Selection wrap, Home/End, PageUp/PageDown
// ---------------------------------------------------------------------------

#[test]
fn selection_wraps_and_home_end_paging_move_it() {
    let mut wizard = wizard(3);
    assert_eq!(selected(&wizard), 0, "root starts on the add action");

    // Down 0 -> 1 -> 2 -> wraps to 0.
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 1);
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 2);
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(
        selected(&wizard),
        0,
        "down from the last row wraps to first"
    );

    // Up 0 -> wraps to 2 -> 1 -> 0.
    feed(&mut wizard, b"\x1b[A");
    assert_eq!(selected(&wizard), 2, "up from the first row wraps to last");
    feed(&mut wizard, b"\x1b[A");
    assert_eq!(selected(&wizard), 1);
    feed(&mut wizard, b"\x1b[A");
    assert_eq!(selected(&wizard), 0);

    // Home / End.
    feed(&mut wizard, b"\x1b[F");
    assert_eq!(selected(&wizard), 2, "end selects the last row");
    feed(&mut wizard, b"\x1b[H");
    assert_eq!(selected(&wizard), 0, "home selects the first row");

    // PageDown clamps at the last row; PageUp at the first row.
    feed(&mut wizard, b"\x1b[6~");
    assert_eq!(selected(&wizard), 2, "page down clamps to the last row");
    feed(&mut wizard, b"\x1b[5~");
    assert_eq!(selected(&wizard), 0, "page up clamps to the first row");
}

// ---------------------------------------------------------------------------
// 4. Breadcrumb / hints follow navigation; Esc at root closes
// ---------------------------------------------------------------------------

#[test]
fn breadcrumb_and_hints_follow_navigation() {
    let mut wizard = wizard(1);
    assert!(wizard.breadcrumb().starts_with("Providers"));
    let root_hints = wizard.hints();

    feed(&mut wizard, b"\r");
    assert_eq!(wizard.breadcrumb(), "Providers / Add");
    let text = frame(&wizard, 80);
    assert!(text.contains("Providers / Add"), "frame: {text:?}");
    assert_ne!(wizard.hints(), root_hints, "hints are contextual");

    feed(&mut wizard, b"\x1b");
    assert_eq!(
        wizard.breadcrumb(),
        "Providers",
        "esc pops back to the root"
    );
    assert_eq!(wizard.hints(), root_hints);

    // The manage and delete actions push their own crumbs.
    feed(&mut wizard, b"\x1b[B");
    feed(&mut wizard, b"\r");
    assert_eq!(wizard.breadcrumb(), "Providers / Manage");
    feed(&mut wizard, b"\x1b");
    feed(&mut wizard, b"\x1b[B");
    feed(&mut wizard, b"\r");
    assert_eq!(wizard.breadcrumb(), "Providers / Delete");
    feed(&mut wizard, b"\x1b");
    assert_eq!(wizard.breadcrumb(), "Providers");

    assert!(!wizard.input(b"\x1b"), "esc at the root closes the wizard");
}

// ---------------------------------------------------------------------------
// 5. Every documented key sequence, split across reads where possible
// ---------------------------------------------------------------------------

#[test]
fn arrow_sequences_move_selection_including_split_reads() {
    let mut wizard = wizard(3);

    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 1, "CSI down");
    feed_split(&mut wizard, b"\x1b[", b"B");
    assert_eq!(selected(&wizard), 2, "split CSI down");
    feed(&mut wizard, b"\x1bOB");
    assert_eq!(selected(&wizard), 0, "SS3 down wraps");
    feed_split(&mut wizard, b"\x1bO", b"B");
    assert_eq!(selected(&wizard), 1, "split SS3 down");

    feed(&mut wizard, b"\x1b[A");
    assert_eq!(selected(&wizard), 0, "CSI up");
    feed_split(&mut wizard, b"\x1b[", b"A");
    assert_eq!(selected(&wizard), 2, "split CSI up wraps");
    feed(&mut wizard, b"\x1bOA");
    assert_eq!(selected(&wizard), 1, "SS3 up");
    feed_split(&mut wizard, b"\x1bO", b"A");
    assert_eq!(selected(&wizard), 0, "split SS3 up wraps");
}

#[test]
fn paging_and_home_end_sequences_including_split_reads() {
    let mut wizard = wizard(3);

    feed(&mut wizard, b"\x1b[6~");
    assert_eq!(selected(&wizard), 2, "PgDn");
    feed_split(&mut wizard, b"\x1b[5", b"~");
    assert_eq!(selected(&wizard), 0, "split PgUp");
    feed(&mut wizard, b"\x1b[5~");
    assert_eq!(selected(&wizard), 0, "PgUp at the top stays");
    feed_split(&mut wizard, b"\x1b[", b"6~");
    assert_eq!(selected(&wizard), 2, "split PgDn clamps to the last row");

    for (bytes, expected, label) in [
        (&b"\x1b[H"[..], 0, "CSI H home"),
        (&b"\x1b[F"[..], 2, "CSI F end"),
        (&b"\x1b[1~"[..], 0, "1~ home"),
        (&b"\x1b[4~"[..], 2, "4~ end"),
        (&b"\x1b[7~"[..], 0, "7~ home"),
        (&b"\x1b[8~"[..], 2, "8~ end"),
    ] {
        feed(&mut wizard, bytes);
        assert_eq!(selected(&wizard), expected, "{label}");
    }

    // Each family split once.
    feed_split(&mut wizard, b"\x1b[", b"H");
    assert_eq!(selected(&wizard), 0, "split CSI H home");
    feed_split(&mut wizard, b"\x1b[", b"F");
    assert_eq!(selected(&wizard), 2, "split CSI F end");
    feed_split(&mut wizard, b"\x1b[1", b"~");
    assert_eq!(selected(&wizard), 0, "split 1~ home");
    feed_split(&mut wizard, b"\x1b[4", b"~");
    assert_eq!(selected(&wizard), 2, "split 4~ end");
    feed_split(&mut wizard, b"\x1b[7", b"~");
    assert_eq!(selected(&wizard), 0, "split 7~ home");
    feed_split(&mut wizard, b"\x1b[8", b"~");
    assert_eq!(selected(&wizard), 2, "split 8~ end");
}

#[test]
fn kitty_arrows_and_backspace_keep_the_wizard_open() {
    let mut wizard = wizard(3);

    feed(&mut wizard, b"\x1b[1;1B");
    assert_eq!(selected(&wizard), 1, "CSI-u style down");
    feed_split(&mut wizard, b"\x1b[1;", b"1A");
    assert_eq!(selected(&wizard), 0, "split CSI-u style up");

    // Backspace has no meaning on the root menu, but must never close it.
    for bytes in [&b"\x08"[..], &b"\x7f"[..]] {
        assert!(wizard.input(bytes), "backspace {bytes:?} keeps the wizard");
        assert_eq!(selected(&wizard), 0, "backspace does not move the cursor");
    }
    assert_eq!(wizard.breadcrumb(), "Providers");
}

#[test]
fn mouse_wheel_and_click_sequences_are_decoded() {
    let mut wizard = wizard(3);

    feed(&mut wizard, b"\x1b[<64;1;2M");
    assert_eq!(selected(&wizard), 2, "wheel up from the first row wraps");
    feed(&mut wizard, b"\x1b[<65;1;2M");
    assert_eq!(selected(&wizard), 0, "wheel down from the last row wraps");
    feed_split(&mut wizard, b"\x1b[<64;1", b"2;3M");
    assert_eq!(selected(&wizard), 2, "split wheel up");

    // The ticket's literal click lands on the blank row (index 3): ignored.
    feed(&mut wizard, b"\x1b[<0;4;6M");
    assert_eq!(selected(&wizard), 2, "out-of-range click is ignored");
    // Row 5 is the third action row (title=1, blank=2, items start at 3).
    feed(&mut wizard, b"\x1b[<0;3;5M");
    assert_eq!(selected(&wizard), 2, "click selects the delete action");
    feed(&mut wizard, b"\x1b[<0;3;3M");
    assert_eq!(selected(&wizard), 0, "click selects the add action");
    // Clicks on the title/blank rows map to nothing.
    for row in 1..=2 {
        let sequence = format!("\x1b[<0;3;{row}M");
        feed(&mut wizard, sequence.as_bytes());
        assert_eq!(selected(&wizard), 0, "click on chrome row {row}");
    }
}

// ---------------------------------------------------------------------------
// 6. Ctrl+C / Ctrl+D semantics
// ---------------------------------------------------------------------------

#[test]
fn polling_between_split_reads_keeps_the_partial_sequence() {
    // `main` calls `tick` (which polls the wizard) before every read, so a
    // sequence split across reads must survive a poll in between.
    let mut wizard = wizard(3);
    feed(&mut wizard, b"\x1b[");
    assert!(!wizard.poll(), "a buffered prefix is not a redraw yet");
    feed(&mut wizard, b"B");
    assert_eq!(selected(&wizard), 1, "split CSI down survives a poll");

    // Same for a split SGR mouse wheel event.
    feed(&mut wizard, b"\x1b[<64;1");
    assert!(!wizard.poll(), "a buffered mouse prefix is not a redraw");
    feed(&mut wizard, b"2;2M");
    assert_eq!(selected(&wizard), 0, "split wheel up survives a poll");
}

#[test]
fn ctrl_c_closes_without_text_input_but_ctrl_d_never_does() {
    let mut wizard = wizard(2);
    assert!(wizard.input(&[4]), "ctrl+d never closes the wizard");
    assert_eq!(wizard.breadcrumb(), "Providers");
    assert!(!wizard.input(&[3]), "ctrl+c closes with no text input");
}

// ---------------------------------------------------------------------------
// 7. Determinism and width bounding
// ---------------------------------------------------------------------------

#[test]
fn render_is_deterministic_and_bounded_by_the_requested_width() {
    let wizard = wizard(3);
    assert_eq!(
        wizard.lines(80),
        wizard.lines(80),
        "render is deterministic"
    );
    assert_eq!(
        wizard.desired_height(),
        wizard.lines(80).len(),
        "desired_height is the natural render height"
    );

    for width in [20usize, 40, 80, 200] {
        let lines = wizard.lines(width);
        assert_eq!(lines, wizard.lines(width), "deterministic at {width}");
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                !line.contains('\n') && !line.contains('\r'),
                "a rendered line never carries a raw newline: {line:?}"
            );
            let readable = plain(line);
            assert!(
                components::width_of(&readable) <= width,
                "line {readable:?} exceeds width {width}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Secret masking
// ---------------------------------------------------------------------------

#[test]
fn wizard_output_never_contains_the_plaintext_api_key() {
    let mut wizard = Wizard::new(secret_config(), PathBuf::from("/tmp/config.toml"));

    // Drive the wizard around every reachable page and input kind.
    for bytes in [
        &b"\x1b[B"[..],
        &b"\x1b[A"[..],
        &b"\r"[..],
        &b"\x1b"[..],
        &b"\x1b[B"[..],
        &b"\r"[..],
        &b"\x1b[B\x1b[B"[..],
        &b"\r"[..],
        &b"\x1b"[..],
        &b"a"[..],
        &b"\x7f"[..],
        &b"\x08"[..],
        &b"\t"[..],
        &b" "[..],
        &b"\x01"[..],
        &b"\x1b[<64;1;2M"[..],
    ] {
        let _ = wizard.input(bytes);
    }

    let text = wizard.lines(80).concat();
    assert!(
        !text.contains("sk-test-123"),
        "frame leaked the secret: {text:?}"
    );
    assert!(!wizard.hints().contains("sk-test-123"));
    assert!(!wizard.status().unwrap_or_default().contains("sk-test-123"));
    let debug = format!("{wizard:?}");
    assert!(!debug.contains("sk-test-123"), "Debug leaked: {debug}");
}

#[test]
fn secret_input_renders_masks_only() {
    let mut secret = components::SecretInput::new();
    secret.set("sk-test-123");
    assert_eq!(secret.masked(), "•".repeat(11));
    assert_eq!(
        components::width_of(&secret.masked()),
        11,
        "one mask glyph per character"
    );
    assert!(!secret.masked().contains("sk-test-123"));
    let debug = format!("{secret:?}");
    assert!(!debug.contains("sk-test-123"), "Debug leaked: {debug}");
    assert_eq!(
        secret.expose(),
        "sk-test-123",
        "expose is the only read path"
    );

    secret.backspace();
    assert_eq!(secret.masked(), "•".repeat(10));
    secret.clear();
    assert!(secret.masked().is_empty());
    assert!(secret.expose().is_empty());
}

// ---------------------------------------------------------------------------
// 9. Retained state across navigation
// ---------------------------------------------------------------------------

#[test]
fn root_selection_survives_page_navigation() {
    let mut wizard = wizard(3);
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 1);

    feed(&mut wizard, b"\r");
    assert_eq!(wizard.breadcrumb(), "Providers / Manage");
    feed(&mut wizard, b"\x1b");
    assert_eq!(wizard.breadcrumb(), "Providers");
    assert_eq!(selected(&wizard), 1, "selection restored after going back");

    feed(&mut wizard, b"\x1b[B");
    assert_eq!(selected(&wizard), 2);
    feed(&mut wizard, b"\r");
    feed(&mut wizard, b"\x1b");
    assert_eq!(selected(&wizard), 2, "selection restored a second time");
}

// ---------------------------------------------------------------------------
// 10. Many providers, narrow terminal
// ---------------------------------------------------------------------------

#[test]
fn many_providers_at_narrow_width_stay_stable() {
    let wizard = wizard(25);
    let lines = wizard.lines(30);
    let text = plain(&lines.concat());

    assert_eq!(text.matches('›').count(), 1, "one marker at width 30");
    assert!(text.contains("Add provider"));
    assert!(
        text.contains("25"),
        "the provider count is still shown: {text:?}"
    );
    for line in &lines {
        let readable = plain(line);
        assert!(
            components::width_of(&readable) <= 30,
            "line {readable:?} exceeds width 30"
        );
        assert!(!readable.contains('\n'));
    }

    // A genuinely too narrow width truncates with `…` instead of overflowing.
    let narrow = wizard.lines(16);
    let narrow_text = plain(&narrow.concat());
    assert!(
        narrow_text.contains('…'),
        "narrow render should truncate with an ellipsis: {narrow_text:?}"
    );
    for line in &narrow {
        let readable = plain(line);
        assert!(
            components::width_of(&readable) <= 16,
            "line {readable:?} exceeds width 16"
        );
    }
}

#[test]
fn truncation_never_splits_graphemes() {
    // Wide grapheme clusters must stay whole and be replaced by `…`.
    let flag = "🇮🇩abc";
    let fitted = components::fit(flag, 3);
    assert!(fitted.ends_with('…'), "truncation marker: {fitted:?}");
    assert!(
        fitted.starts_with('🇮'),
        "the flag grapheme must not be split: {fitted:?}"
    );
    assert!(components::width_of(&fitted) <= 3);

    let combining = "e\u{301}e\u{301}e\u{301}";
    let fitted = components::fit(combining, 2);
    assert!(components::width_of(&fitted) <= 2, "{fitted:?}");
    // `e` + combining acute is a single grapheme of width 1; never emit a lone
    // combining mark.
    assert!(!fitted.starts_with('\u{301}'));
}

// ---------------------------------------------------------------------------
// Carried over verbatim from the original inline `mod tests` in `mod.rs`
// ---------------------------------------------------------------------------

fn labels(wizard: &Wizard) -> Vec<String> {
    wizard
        .lines(80)
        .iter()
        .skip(2)
        .take_while(|line| !line.is_empty())
        .map(|line| plain(line).trim_end().to_owned())
        .collect()
}

#[test]
fn root_without_providers_only_offers_add() {
    let wizard = wizard(0);
    assert_eq!(
        labels(&wizard),
        vec!["  › Add provider".to_owned()],
        "root menu with no providers"
    );
    assert_eq!(wizard.hints(), "↑↓ select    enter continue    esc close");
    assert_eq!(wizard.breadcrumb(), "Providers");
    assert_eq!(wizard.status(), None);
    assert_eq!(wizard.desired_height(), 5);
}

#[test]
fn root_with_providers_shows_inline_count() {
    let wizard = wizard(3);
    let labels = labels(&wizard);
    assert_eq!(labels.len(), 3);
    assert!(labels[0].ends_with("Add provider"));
    let manage = &labels[1];
    assert_eq!(
        manage, "    Manage provider (3)",
        "unexpected manage row: {manage:?}"
    );
    assert_eq!(
        plain(&wizard.lines(200)[3]),
        plain(&wizard.lines(80)[3]),
        "wide terminal keeps the count paired with the label"
    );
    assert!(labels[2].ends_with("Delete provider"));
}

#[test]
fn selection_highlights_actions_but_keeps_counts_muted() {
    let mut wizard = wizard(3);
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(
        wizard.lines(80)[3],
        format!("{ACCENT}  › Manage provider{RESET} {MUTED}(3){RESET}")
    );
    assert_eq!(wizard.lines(80)[4], "    Delete provider");
    feed(&mut wizard, b"\x1b[B");
    assert_eq!(
        wizard.lines(80)[4],
        format!("{DANGER}  › Delete provider{RESET}")
    );
}

#[test]
fn arrows_wrap_and_home_end() {
    let mut wizard = wizard(2);
    assert!(wizard.input(b"\x1b[A"));
    assert_eq!(wizard.root.selected, 2, "up from first wraps to last");
    assert!(wizard.input(b"\x1b[B"));
    assert_eq!(wizard.root.selected, 0, "down from last wraps to first");
    assert!(wizard.input(b"\x1b[F"));
    assert_eq!(wizard.root.selected, 2);
    assert!(wizard.input(b"\x1b[H"));
    assert_eq!(wizard.root.selected, 0);
}

#[test]
fn double_escape_pops_two_pages_but_one_esc_at_root_closes() {
    let mut wizard = wizard(0);
    feed(&mut wizard, b"\r");
    assert_eq!(*wizard.current(), Page::AddProtocol);
    feed(&mut wizard, b"\r");
    assert_eq!(*wizard.current(), Page::AddName, "on a child page");

    // A rapid double tap arrives as one read: both Esc are honoured.
    assert!(wizard.input(b"\x1b\x1b"), "still open after two pops");
    assert_eq!(wizard.breadcrumb(), "Providers", "two pages were popped");
    assert_eq!(*wizard.current(), Page::Root);

    assert!(!wizard.input(b"\x1b"), "esc at root still closes");
}

#[test]
fn esc_closes_and_ctrl_d_does_not() {
    let mut wizard = wizard(0);
    assert!(wizard.input(&[4]), "ctrl+d never closes the wizard");
    assert!(!wizard.input(b"\x1b"), "esc at root closes");
    assert!(!wizard.input(&[3]), "ctrl+c closes the root menu");
    assert_eq!(wizard.status(), None, "still open: input only read state");
}

#[test]
fn enter_pushes_placeholder_and_esc_pops() {
    let mut wizard = wizard(0);
    assert!(wizard.input(b"\r"));
    assert_eq!(wizard.breadcrumb(), "Providers / Add");
    // The `Todo` placeholder was replaced by the real add flow, whose first
    // page is the protocol choice (behaviour B4a).
    let lines = wizard.lines(80).concat();
    assert!(plain(&lines).contains("Select API protocol"));
    assert!(wizard.input(b"\x1b"));
    assert_eq!(wizard.breadcrumb(), "Providers");
}

#[test]
fn lines_are_deterministic_styled_and_background_free() {
    let wizard = wizard(3);
    let first = wizard.lines(80);
    let second = wizard.lines(80);
    assert_eq!(first, second);
    for line in &first {
        assert!(!line.contains("\x1b[48;"), "no background colour: {line:?}");
        assert!(
            !line.contains("\x1b[K"),
            "renderer owns erase-to-eol: {line:?}"
        );
        assert!(
            !line.contains('\x1b') || line.ends_with(RESET),
            "coloured line ends with reset: {line:?}"
        );
        assert!(components::width_of(&plain(line)) <= 80);
    }
    assert!(first[0].contains("Providers"));
    assert!(first[0].starts_with(TITLE) && first[0].ends_with(RESET));
}
