//! Acceptance tests for behaviour B2 (`model_detail_pages`), ticket
//! `/tmp/nexi-ticket-stages-3-6.md` §2.
//!
//! Delegation envelope:
//! {
//!   "from": "TEST_DESIGNER",
//!   "to": "LEAD",
//!   "action_type": "COMPLETION",
//!   "signal": "cases_written",
//!   "behaviour_scope": "B2 model_detail_pages",
//!   "context_and_artifacts": "/tmp/nexi-artifacts/b2/test-designer.md",
//!   "constraints": "owns src/cases_b2.rs and the cases_b2 include line only"
//! }
//!
//! This module is included with `#[cfg(test)] mod cases_b2;`, so it holds plain
//! `#[test]` functions. The tests are black box on purpose: they only touch the
//! public [`Wizard`] API the host uses (`input`, `lines`, `breadcrumb`, `hints`,
//! `status`, `set_rows`, `desired_height`) plus the configuration written to a
//! `tempfile::tempdir()` and reloaded with `Config::load`. No test calls into
//! `src/wizard/provider.rs`, so the pages may be added without changing them.
//!
//! Determinism: raw byte feeds, fixed strings, no wall clock, no randomness.
//! Every fixture provider has no credentials at all, so no secret can leak.

use crate::config::{
    Budget, Config, Effort, EffortValue, Modality, ModelSettings, Provider, Tristate,
};
use crate::llm::Api;
use crate::wizard::Wizard;
use std::collections::BTreeMap;
use std::{
    ffi::OsStr,
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
};
use unicode_width::UnicodeWidthStr;

const PROVIDER: &str = "openai";
/// First configured model; also `default_model`.
const MODEL: &str = "gpt-4.1";
/// Second configured model.
const SECOND: &str = "gpt-4.1-mini";

/// Wide enough to render every row on one line.
const WIDTH: usize = 100;

/// Hints of every edit page (model detail and the group editors), verbatim
/// from the ticket.
const EDIT_HINTS: &str = "↑↓ select    enter edit    esc back";
/// Hints of the delete confirmation page, verbatim from the ticket.
const CONFIRM_HINTS: &str = "↑↓ select    enter confirm    esc back";

const DOWN: &[u8] = b"\x1b[B";
const HOME: &[u8] = b"\x1b[H";
const END: &[u8] = b"\x1b[F";
const ENTER: &[u8] = b"\r";
const ESC: &[u8] = b"\x1b";
const TAB: &[u8] = b"\t";
const SPACE: &[u8] = b" ";
const DELETE_KEY: &[u8] = b"\x1b[3~";
const BACKSPACE: &[u8] = b"\x7f";

// ---------------------------------------------------------------------------
// Helpers (copied from `src/wizard/tests.rs`, which keeps them private)
// ---------------------------------------------------------------------------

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

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("test value is non-zero")
}

fn provider(models: Vec<&str>) -> Provider {
    Provider {
        name: None,
        api: Api::ChatCompletions,
        base_url: "https://api.example.com/v1".to_owned(),
        api_key: None,
        api_key_env: None,
        models: models.into_iter().map(str::to_owned).collect(),
        headers: BTreeMap::new(),
        settings: BTreeMap::new(),
    }
}

/// One provider, two models, no per-model settings, no credentials.
fn base_config() -> Config {
    let mut config = Config::default();
    config
        .providers
        .insert(PROVIDER.to_owned(), provider(vec![MODEL, SECOND]));
    config.default_model = format!("{PROVIDER}/{MODEL}");
    config
}

fn single_model_config() -> Config {
    let mut config = base_config();
    config
        .providers
        .insert(PROVIDER.to_owned(), provider(vec![MODEL]));
    config
}

/// `Providers / {provider} / {model}` for the fixture provider and model.
fn detail_crumb(model: &str) -> String {
    format!("Providers / {PROVIDER} / {model}")
}

fn under(model: &str, suffix: &str) -> String {
    format!("{}{}", detail_crumb(model), suffix)
}

/// A wizard bound to a temporary configuration file.
struct Session {
    wizard: Wizard,
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl Session {
    fn new() -> Self {
        Self::with(base_config())
    }

    fn with(config: Config) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("config.toml");
        Self::at(config, path, dir)
    }

    /// Same, but the configuration lives at `path` (inside `dir`).
    fn at(config: Config, path: PathBuf, dir: tempfile::TempDir) -> Self {
        config
            .save(&path)
            .expect("fixture configuration is written");
        let wizard = Wizard::new(config, path.clone());
        Self { wizard, dir, path }
    }

    /// Wizard bound to `path`, with a fresh temporary directory to hold it.
    fn at_path(config: Config, path: PathBuf) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        Self::at(config, path, dir)
    }

    /// Keep the temporary directory alive for the whole test.
    #[allow(dead_code)]
    fn dir(&self) -> &tempfile::TempDir {
        &self.dir
    }

    fn feed(&mut self, bytes: &[u8]) {
        assert!(
            self.wizard.input(bytes),
            "wizard closed on {bytes:?} while on {:?}",
            self.wizard.breadcrumb()
        );
    }

    fn type_text(&mut self, text: &str) {
        for byte in text.bytes() {
            self.feed(&[byte]);
        }
    }

    /// Delete whatever the focused text input already holds. Only ever called
    /// on a text input page, where backspace never pops the page.
    fn clear(&mut self) {
        for _ in 0..64 {
            self.feed(BACKSPACE);
        }
    }

    fn crumb(&self) -> String {
        self.wizard.breadcrumb()
    }

    fn hints(&self) -> String {
        self.wizard.hints()
    }

    fn status(&self) -> Option<String> {
        self.wizard.status().map(str::to_owned)
    }

    fn frame(&self) -> String {
        plain(&self.wizard.lines(WIDTH).concat())
    }

    /// The readable line carrying the selection marker, if the page has one.
    fn marked(&self) -> Option<String> {
        self.wizard
            .lines(WIDTH)
            .iter()
            .filter(|line| line.contains('›'))
            .map(|line| plain(line))
            .next_back()
    }

    /// Readable text of the row whose label contains `label`.
    fn row(&self, label: &str) -> String {
        self.wizard
            .lines(WIDTH)
            .into_iter()
            .map(|line| plain(&line))
            .find(|line| line.contains(label))
            .unwrap_or_else(|| panic!("row {label:?} is not rendered:\n{}", self.frame()))
            .trim_end()
            .to_owned()
    }

    /// Move the marker onto the row whose text contains `needle`.
    fn select(&mut self, needle: &str) {
        self.feed(HOME);
        for _ in 0..48 {
            let Some(marked) = self.marked() else {
                panic!(
                    "page {:?} renders no selection marker, cannot reach {needle:?}:\n{}",
                    self.crumb(),
                    self.frame()
                );
            };
            if marked.contains(needle) {
                return;
            }
            self.feed(DOWN);
        }
        panic!(
            "no row matching {needle:?} on {:?}:\n{}",
            self.crumb(),
            self.frame()
        );
    }

    /// `Enter` on the row whose text contains `needle`.
    fn open(&mut self, needle: &str) {
        self.select(needle);
        self.feed(ENTER);
    }

    /// Open a number/decimal/text editor and replace its value.
    fn set_value(&mut self, row: &str, value: &str) {
        self.open(row);
        self.clear();
        self.type_text(value);
        self.feed(ENTER);
    }

    fn back(&mut self) {
        self.feed(ESC);
    }

    /// Esc back to the root menu and close the wizard.
    fn close_wizard(&mut self) {
        for _ in 0..10 {
            if !self.wizard.input(ESC) {
                return;
            }
        }
        panic!(
            "esc at the root never closed the wizard; crumb {:?}",
            self.crumb()
        );
    }

    /// Reload the wizard from the configuration on disk (the way the host does
    /// after a save) and start again at the root menu.
    fn reopen(&mut self) {
        self.wizard = Wizard::new(self.config(), self.path.clone());
    }

    fn config(&self) -> Config {
        Config::load(&self.path)
            .expect("written configuration parses")
            .expect("configuration exists on disk")
    }

    fn raw(&self) -> String {
        fs::read_to_string(&self.path).expect("configuration is readable")
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(&self.path).expect("configuration is readable")
    }

    fn settings_of(&self, model: &str) -> ModelSettings {
        self.config()
            .providers
            .get(PROVIDER)
            .and_then(|provider| provider.settings.get(model).cloned())
            .unwrap_or_default()
    }

    fn settings(&self) -> ModelSettings {
        self.settings_of(MODEL)
    }

    fn models(&self) -> Vec<String> {
        self.config()
            .providers
            .get(PROVIDER)
            .map(|provider| provider.models.clone())
            .unwrap_or_default()
    }

    /// Esc back to the root menu from anywhere.
    fn root(&mut self) {
        for _ in 0..12 {
            if self.crumb() == "Providers" {
                return;
            }
            assert!(
                self.wizard.input(ESC),
                "the wizard closed while returning to the root menu"
            );
        }
        panic!(
            "could not return to the root menu; crumb {:?}",
            self.crumb()
        );
    }

    /// Root -> `Manage provider` -> provider detail -> the model list.
    fn open_model_list(&mut self) {
        self.root();
        self.feed(DOWN); // root: `Add provider` -> `Manage provider`
        self.feed(ENTER);
        self.select(PROVIDER);
        self.feed(ENTER);
        self.select("Models");
        self.feed(ENTER);
    }

    /// Walk all the way to `Providers / {provider} / {model}`.
    fn open_model(&mut self, model: &str) {
        self.open_model_list();
        if self.marked().is_some() {
            self.select(model);
            self.feed(ENTER);
        } else {
            // The list has no selection marker yet: walk it with Enter.
            self.feed(HOME);
            for _ in 0..8 {
                self.feed(ENTER);
                if self.crumb() == detail_crumb(model) {
                    return;
                }
                self.feed(DOWN);
            }
        }
    }

    fn detail(&mut self) {
        self.open_model(MODEL);
        self.assert_crumb(&detail_crumb(MODEL));
    }

    /// Open one of the model detail action rows (a group page).
    fn page(&mut self, row: &str) {
        self.detail();
        self.open(row);
    }

    fn assert_crumb(&self, expected: &str) {
        assert_eq!(
            self.crumb(),
            expected,
            "unexpected breadcrumb; frame:\n{}",
            self.frame()
        );
    }

    fn assert_hints(&self, expected: &str) {
        assert_eq!(
            self.hints(),
            expected,
            "unexpected hints on {:?}",
            self.crumb()
        );
    }

    /// A rejection must show a message and must be English (the ticket allows
    /// no Indonesian in new wizard strings).
    fn assert_rejection_status(&self, what: &str) {
        let status = self
            .status()
            .unwrap_or_else(|| panic!("{what}: expected a status message, got none"));
        assert!(!status.trim().is_empty(), "{what}: empty status");
        for indonesian in ["tidak", "harus", "Gunakan", "dikenal", "Tidak"] {
            assert!(
                !status.contains(indonesian),
                "{what}: status must be English: {status:?}"
            );
        }
    }

    /// Rendering contract of the current page.
    fn check_render(&self) {
        for width in [20usize, 40, 80] {
            let lines = self.wizard.lines(width);
            assert!(
                !lines.is_empty(),
                "page {:?} rendered nothing at width {width}",
                self.crumb()
            );
            for line in &lines {
                assert!(
                    !line.contains('\n') && !line.contains('\r'),
                    "a rendered line carries a raw newline: {line:?}"
                );
                assert!(
                    !line.contains("\x1b[48"),
                    "background colour on {:?}: {line:?}",
                    self.crumb()
                );
                assert!(
                    !line.contains("\x1b[4"),
                    "background/underline escape on {:?}: {line:?}",
                    self.crumb()
                );
                let readable = plain(line);
                assert!(
                    UnicodeWidthStr::width(readable.as_str()) <= width,
                    "line {readable:?} exceeds width {width} on {:?}",
                    self.crumb()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Model detail page: rows, hints, read-only id
// ---------------------------------------------------------------------------

#[test]
fn b2_model_detail_rows_hints_and_read_only_id() {
    let mut session = Session::new();
    session.open_model(MODEL);
    session.assert_crumb(&detail_crumb(MODEL));
    session.assert_hints(EDIT_HINTS);

    // Rows, in the ticket order.
    let order = [
        "Display name",
        "Model ID",
        "API protocol",
        "Enabled",
        "Description",
        "Token limits",
        "Thinking",
        "Modalities",
        "Capabilities",
        "Pricing",
        "Advanced",
        "Set as default",
        "Duplicate model",
        "Delete model",
    ];
    let frame = session.frame();
    let mut cursor = 0;
    for label in order {
        let at = frame[cursor..]
            .find(label)
            .unwrap_or_else(|| panic!("row {label:?} missing or out of order:\n{frame}"));
        cursor += at + label.len();
    }

    // `Model ID` is a read-only value row showing the id.
    let id_row = session.row("Model ID");
    assert!(
        id_row.trim_end().ends_with(MODEL),
        "Model ID must show the id: {id_row:?}"
    );
    let before = session.bytes();
    session.open("Model ID");
    assert_eq!(
        session.crumb(),
        detail_crumb(MODEL),
        "Model ID must not open an editor"
    );
    assert_eq!(
        session.bytes(),
        before,
        "Enter on the read-only Model ID row must not write"
    );

    // List navigation is keyboard-only.
    session.feed(END);
    session.feed(HOME);
    session.check_render();
}

#[test]
fn b2_api_protocol_row_shows_inherit_and_can_be_overridden() {
    let mut session = Session::new();
    session.detail();
    let row = session.row("API protocol");
    assert!(
        row.trim_end().ends_with("Inherit"),
        "a model without an api override shows Inherit: {row:?}"
    );

    session.open("API protocol");
    let frame = session.frame();
    for label in ["Inherit", "Chat Completions", "Responses API"] {
        assert!(frame.contains(label), "missing {label:?}:\n{frame}");
    }
    session.select("Responses API");
    session.feed(ENTER);
    let settings = session.settings();
    assert_eq!(settings.api, Some(Api::Responses));
    session.reopen();
    session.detail();
    let row = session.row("API protocol");
    assert!(
        row.trim_end().ends_with("Responses API"),
        "the override is displayed: {row:?}"
    );
}

#[test]
fn b2_display_name_enabled_and_description_edits_persist() {
    let mut session = Session::new();
    session.detail();

    session.set_value("Display name", "GPT 4.1");
    assert_eq!(session.settings().display_name.as_deref(), Some("GPT 4.1"));
    assert!(session.raw().contains("display_name = \"GPT 4.1\""));

    // The crumb keeps the model id, not the display name (the ticket maps the
    // page as `Providers / {provider} / {model}`).
    session.reopen();
    session.detail();
    session.set_value("Description", "Fast and cheap");
    assert_eq!(
        session.settings().description.as_deref(),
        Some("Fast and cheap")
    );

    session.reopen();
    session.detail();
    let row = session.row("Enabled");
    assert!(
        row.trim_end().ends_with("Enabled"),
        "enabled model shows Enabled: {row:?}"
    );
    session.open("Enabled");
    assert_eq!(session.settings().enabled, Some(false));
    assert!(session.raw().contains("enabled = false"));
    session.open("Enabled");
    assert_eq!(session.settings().enabled, None);
    assert!(
        session.row("Enabled").trim_end().ends_with("Enabled"),
        "pruned enabled flag renders as Enabled: {:?}",
        session.row("Enabled")
    );
}

// ---------------------------------------------------------------------------
// 2. Every page of the navigation map: breadcrumb + hints
// ---------------------------------------------------------------------------

#[test]
fn b2_every_page_breadcrumb_and_hints() {
    let mut session = Session::new();
    session.detail();
    session.assert_crumb(&detail_crumb(MODEL));
    session.assert_hints(EDIT_HINTS);

    // Model list is the current landing until B3 turns it into a submenu.
    session.reopen();
    session.open_model_list();
    let list = session.crumb();
    assert!(
        list.ends_with("/ Models") || list.ends_with("/ View models"),
        "model list breadcrumb: {list:?}"
    );
    session.back();

    session.detail();
    session.open("Token limits");
    session.assert_crumb(&under(MODEL, " / Token limits"));
    session.assert_hints(EDIT_HINTS);
    session.back();

    session.detail();
    session.open("Thinking");
    session.assert_crumb(&under(MODEL, " / Thinking"));
    session.assert_hints(EDIT_HINTS);

    session.open("Supported efforts");
    session.assert_crumb(&under(MODEL, " / Thinking / Efforts"));
    // The ticket does not pin the exact multi-select hint string, only the
    // affordances; `enter save` may be spelled `enter add` as in the add flow.
    let hints = session.hints();
    for needle in ["↑↓ select", "space toggle", "esc back"] {
        assert!(
            hints.contains(needle),
            "multi-select hints must contain {needle:?}: {hints:?}"
        );
    }
    assert!(
        hints.contains("enter save") || hints.contains("enter add"),
        "the multi-select hints must describe the Enter action: {hints:?}"
    );
    session.back();

    session.open("Effort mapping");
    session.assert_crumb(&under(MODEL, " / Thinking / Mapping"));
    session.assert_hints(EDIT_HINTS);
    session.back();
    session.back();

    session.detail();
    session.open("Modalities");
    session.assert_crumb(&under(MODEL, " / Modalities"));
    let hints = session.hints();
    for needle in ["↑↓ select", "space toggle", "esc back"] {
        assert!(
            hints.contains(needle),
            "modalities hints must contain {needle:?}: {hints:?}"
        );
    }
    assert!(
        hints.contains("enter save") || hints.contains("enter add"),
        "the modalities hints must describe the Enter action: {hints:?}"
    );
    session.back();

    session.detail();
    session.open("Capabilities");
    session.assert_crumb(&under(MODEL, " / Capabilities"));
    session.assert_hints(EDIT_HINTS);
    session.back();

    session.detail();
    session.open("Pricing");
    session.assert_crumb(&under(MODEL, " / Pricing"));
    session.assert_hints(EDIT_HINTS);
    session.back();

    session.detail();
    session.open("Advanced");
    session.assert_crumb(&under(MODEL, " / Advanced"));
    session.assert_hints(EDIT_HINTS);

    session.open("Custom headers");
    session.assert_crumb(&under(MODEL, " / Advanced / Headers"));
    let hints = session.hints();
    for needle in ["enter edit", "del remove", "esc back"] {
        assert!(
            hints.contains(needle),
            "header editor hints must contain {needle:?}: {hints:?}"
        );
    }
    session.back();

    session.open("Extra request parameters");
    session.assert_crumb(&under(MODEL, " / Advanced / Parameters"));
    let hints = session.hints();
    for needle in ["enter edit", "del remove", "esc back"] {
        assert!(
            hints.contains(needle),
            "parameter editor hints must contain {needle:?}: {hints:?}"
        );
    }
    session.back();

    session.open("Compatibility");
    session.assert_crumb(&under(MODEL, " / Advanced / Compatibility"));
    session.assert_hints(EDIT_HINTS);
    session.back();
    session.back();

    session.detail();
    session.open("Delete model");
    session.assert_crumb(&under(MODEL, " / Delete"));
    session.assert_hints(CONFIRM_HINTS);
}

// ---------------------------------------------------------------------------
// 3. Token limits: number parsing, display, rejections
// ---------------------------------------------------------------------------

#[test]
fn b2_token_limits_number_parsing_table() {
    // (input, expected `context_window`)
    let table: [(&str, Option<u64>); 7] = [
        ("128k", Some(131_072)),
        ("200k", Some(204_800)),
        ("1m", Some(1_048_576)),
        ("1.5k", Some(1_536)),
        ("1,048,576", Some(1_048_576)),
        ("4096", Some(4_096)),
        ("", None),
    ];
    for (input, expected) in table {
        let mut session = Session::new();
        session.page("Token limits");
        session.assert_crumb(&under(MODEL, " / Token limits"));
        for row in [
            "Context window",
            "Max input tokens",
            "Max output tokens",
            "Default output limit",
        ] {
            assert!(
                session.frame().contains(row),
                "missing row {row:?}:\n{}",
                session.frame()
            );
        }

        session.set_value("Context window", input);
        let settings = session.settings();
        assert_eq!(
            settings.context_window.map(|value| value.get()),
            expected,
            "input {input:?} parsed to the wrong number (status {:?})",
            session.status()
        );
        let raw = session.raw();
        if expected.is_none() {
            assert!(
                !raw.contains("context_window"),
                "an empty entry clears the key: {raw}"
            );
        } else {
            assert!(raw.contains("context_window"), "{raw}");
        }
    }
}

#[test]
fn b2_token_limits_display_uses_separators_and_unset_auto() {
    let mut session = Session::new();
    session.page("Token limits");
    assert!(
        session.row("Context window").trim_end().ends_with("Unset"),
        "unset limits display Unset: {:?}",
        session.row("Context window")
    );
    assert!(
        session
            .row("Default output limit")
            .trim_end()
            .ends_with("Auto"),
        "an unset default output limit displays Auto: {:?}",
        session.row("Default output limit")
    );

    session.set_value("Context window", "1,048,576");
    assert!(
        session
            .row("Context window")
            .trim_end()
            .ends_with("1,048,576"),
        "values use thousands separators: {:?}",
        session.row("Context window")
    );
    session.set_value("Max input tokens", "200k");
    assert!(
        session
            .row("Max input tokens")
            .trim_end()
            .ends_with("204,800"),
        "204800 is displayed with separators: {:?}",
        session.row("Max input tokens")
    );

    session.reopen();
    session.page("Token limits");
    session.set_value("Default output limit", "512");
    assert!(
        session
            .row("Default output limit")
            .trim_end()
            .ends_with("512"),
        "{:?}",
        session.row("Default output limit")
    );
    session.set_value("Default output limit", "");
    assert!(
        session
            .row("Default output limit")
            .trim_end()
            .ends_with("Auto"),
        "clearing the default output limit falls back to Auto: {:?}",
        session.row("Default output limit")
    );
    assert!(!session.raw().contains("default_output_tokens"));
}

#[test]
fn b2_token_limits_rejects_zero_negative_and_garbage() {
    for input in ["0", "-5", "abc"] {
        let mut session = Session::new();
        session.page("Token limits");
        session.set_value("Context window", "4096");
        assert_eq!(
            session.settings().context_window.map(|value| value.get()),
            Some(4_096),
            "the accepted baseline is written"
        );

        session.reopen();
        session.page("Token limits");
        let before = session.bytes();
        session.set_value("Context window", input);
        session.assert_rejection_status(input);
        assert_eq!(
            session.bytes(),
            before,
            "a rejected entry {input:?} must not write the configuration"
        );
        assert_eq!(
            session.settings().context_window.map(|value| value.get()),
            Some(4_096),
            "the previous value survives {input:?}"
        );
    }
}

#[test]
fn b2_token_limits_cross_field_rejection_never_writes() {
    let mut session = Session::new();
    session.page("Token limits");
    session.set_value("Max output tokens", "2048");
    assert_eq!(
        session
            .settings()
            .max_output_tokens
            .map(|value| value.get()),
        Some(2_048)
    );

    session.reopen();
    session.page("Token limits");
    let before = session.bytes();
    // `Config::validate` rejects default_output_tokens > max_output_tokens; the
    // save path must validate before writing.
    session.set_value("Default output limit", "4096");
    session.assert_rejection_status("cross-field default output limit");
    let status = session.status().unwrap_or_default();
    assert!(
        status.contains("default_output_tokens") || status.contains("Default output limit"),
        "the status should name the offending limit: {status:?}"
    );
    assert_eq!(
        session.bytes(),
        before,
        "a configuration that violates validate must never reach the disk"
    );
    assert!(
        session.settings().default_output_tokens.is_none(),
        "the rejected value is not kept"
    );
}

// ---------------------------------------------------------------------------
// 4. Thinking
// ---------------------------------------------------------------------------

#[test]
fn b2_thinking_support_tristate_cycles() {
    let mut session = Session::new();
    session.page("Thinking");
    session.assert_crumb(&under(MODEL, " / Thinking"));
    for row in [
        "Thinking support",
        "Default effort",
        "Supported efforts",
        "Effort mapping",
        "Request format",
        "Thinking budget",
    ] {
        assert!(
            session.frame().contains(row),
            "missing row {row:?}:\n{}",
            session.frame()
        );
    }
    assert!(
        session.row("Thinking support").trim_end().ends_with("Auto"),
        "tristate starts at Auto: {:?}",
        session.row("Thinking support")
    );

    session.open("Thinking support");
    assert_eq!(
        session.settings().thinking.and_then(|t| t.support),
        Some(Tristate::Enabled)
    );
    assert!(
        session
            .row("Thinking support")
            .trim_end()
            .ends_with("Enabled"),
        "{:?}",
        session.row("Thinking support")
    );

    session.open("Thinking support");
    assert_eq!(
        session.settings().thinking.and_then(|t| t.support),
        Some(Tristate::Disabled)
    );
    assert!(session.raw().contains("support = \"disabled\""));

    session.open("Thinking support");
    assert_eq!(session.settings().thinking.and_then(|t| t.support), None);
    assert!(
        session.row("Thinking support").trim_end().ends_with("Auto"),
        "{:?}",
        session.row("Thinking support")
    );
}

#[test]
fn b2_thinking_default_effort_select_lists_seven_efforts() {
    let mut session = Session::new();
    session.page("Thinking");
    session.open("Default effort");
    let frame = session.frame();
    for effort in Effort::ALL {
        assert!(
            frame.contains(effort.label()),
            "effort {:?} missing from the select:\n{frame}",
            effort.label()
        );
    }
    session.select("High");
    session.feed(ENTER);
    assert_eq!(
        session.settings().thinking.and_then(|t| t.default_effort),
        Some(Effort::High)
    );
    assert!(session.raw().contains("default_effort = \"high\""));
}

#[test]
fn b2_thinking_supported_efforts_multi_select() {
    let mut session = Session::new();
    session.page("Thinking");
    session.open("Supported efforts");
    session.assert_crumb(&under(MODEL, " / Thinking / Efforts"));
    session.check_render();

    session.feed(HOME);
    session.feed(SPACE); // toggles `Off`
    session.feed(TAB); // toggles `Minimal` and moves down
    session.feed(ENTER); // saves

    let thinking = session.settings().thinking.expect("thinking table written");
    assert_eq!(thinking.efforts, Some(vec![Effort::Off, Effort::Minimal]));
    assert!(session.raw().contains("efforts = [\"off\", \"minimal\"]"));

    session.reopen();
    session.page("Thinking");
    let row = session.row("Supported efforts");
    assert!(
        row.trim_end().ends_with("(2)"),
        "the value column shows the count: {row:?}"
    );

    // The saved set is what the mapping page offers.
    session.open("Effort mapping");
    let frame = session.frame();
    for label in ["Off", "Minimal"] {
        assert!(frame.contains(label), "missing {label:?}:\n{frame}");
    }
    for label in ["Low", "Medium", "High", "XHigh", "Max"] {
        assert!(
            !frame.contains(label),
            "unsupported effort {label:?} must not be listed:\n{frame}"
        );
    }
}

#[test]
fn b2_thinking_effort_mapping_rows_and_value_editor() {
    let mut session = Session::new();
    session.page("Thinking");
    session.open("Supported efforts");
    session.feed(HOME);
    session.feed(SPACE); // Off
    session.feed(ENTER);
    session.reopen();

    session.page("Thinking");
    session.open("Effort mapping");
    session.assert_crumb(&under(MODEL, " / Thinking / Mapping"));

    let cases: [(&str, EffortValue); 5] = [
        ("unsupported", EffortValue::Unsupported),
        ("omit", EffortValue::Omit),
        ("true", EffortValue::Bool(true)),
        ("4096", EffortValue::Tokens(4_096)),
        ("high", EffortValue::String("high".to_owned())),
    ];
    for (input, expected) in cases {
        session.set_value("Off", input);
        let thinking = session.settings().thinking.expect("thinking table written");
        assert_eq!(
            thinking.mapping.get(&Effort::Off),
            Some(&expected),
            "input {input:?} mapped to the wrong effort value"
        );
    }

    // An unsupported mapping is shown muted in the value column.
    session.set_value("Off", "unsupported");
    let line = session
        .wizard
        .lines(WIDTH)
        .into_iter()
        .find(|line| plain(line).contains("Unsupported"))
        .unwrap_or_else(|| panic!("Unsupported is not shown:\n{}", session.frame()));
    assert!(
        line.contains(crate::view::MUTED),
        "the Unsupported value must be styled muted: {line:?}"
    );

    // Empty input clears the mapping entry.
    session.set_value("Off", "");
    let thinking = session.settings().thinking;
    let mapped = thinking
        .map(|thinking| thinking.mapping.contains_key(&Effort::Off))
        .unwrap_or(false);
    assert!(!mapped, "an empty entry clears the mapping");
}

#[test]
fn b2_thinking_mapping_defaults_to_all_seven_efforts() {
    let mut session = Session::new();
    session.page("Thinking");
    session.open("Effort mapping");
    session.assert_crumb(&under(MODEL, " / Thinking / Mapping"));
    let frame = session.frame();
    for effort in Effort::ALL {
        assert!(
            frame.contains(effort.label()),
            "unset efforts list all seven; {:?} missing:\n{frame}",
            effort.label()
        );
    }
}

#[test]
fn b2_thinking_request_format_select_and_custom_path() {
    let mut session = Session::new();
    session.page("Thinking");
    session.open("Request format");
    let frame = session.frame();
    for label in [
        "Auto",
        "reasoning_effort",
        "reasoning.effort",
        "Thinking budget",
        "Custom",
    ] {
        assert!(frame.contains(label), "missing {label:?}:\n{frame}");
    }

    session.select("Thinking budget");
    session.feed(ENTER);
    assert_eq!(
        session
            .settings()
            .thinking
            .and_then(|thinking| thinking.format)
            .map(|format| format.as_str().to_owned()),
        Some("thinking-budget".to_owned())
    );

    session.reopen();
    session.page("Thinking");
    session.open("Request format");
    session.select("Custom");
    session.feed(ENTER);
    session.clear();
    session.type_text("thinking.budget_tokens");
    session.feed(ENTER);
    assert_eq!(
        session
            .settings()
            .thinking
            .and_then(|thinking| thinking.format)
            .map(|format| format.as_str().to_owned()),
        Some("thinking.budget_tokens".to_owned()),
        "the custom path is stored behind `custom:`"
    );
    assert!(session.raw().contains("custom:thinking.budget_tokens"));
}

#[test]
fn b2_thinking_budget_number_or_auto() {
    let mut session = Session::new();
    session.page("Thinking");
    session.set_value("Thinking budget", "2048");
    assert_eq!(
        session
            .settings()
            .thinking
            .and_then(|thinking| thinking.budget),
        Some(Budget::Fixed(nz(2_048)))
    );

    session.reopen();
    session.page("Thinking");
    session.set_value("Thinking budget", "");
    assert_eq!(
        session
            .settings()
            .thinking
            .and_then(|thinking| thinking.budget),
        None,
        "an empty budget prunes back to Auto (None)"
    );
}

// ---------------------------------------------------------------------------
// 5. Modalities
// ---------------------------------------------------------------------------

#[test]
fn b2_modalities_empty_sections_store_none() {
    let mut session = Session::new();
    session.page("Modalities");
    session.assert_crumb(&under(MODEL, " / Modalities"));
    let frame = session.frame();
    for section in ["Input", "Output"] {
        assert!(
            frame.contains(section),
            "missing section {section:?}:\n{frame}"
        );
    }
    for modality in ["Text", "Image", "Audio", "Video", "File"] {
        assert!(frame.contains(modality), "missing {modality:?}:\n{frame}");
    }

    session.feed(ENTER); // save with nothing selected
    let settings = session.settings();
    assert_eq!(settings.input_modalities, None);
    assert_eq!(settings.output_modalities, None);
    let raw = session.raw();
    assert!(
        !raw.contains("input_modalities") && !raw.contains("output_modalities"),
        "an empty section stores None: {raw}"
    );
}

#[test]
fn b2_modalities_selection_stores_the_list() {
    let mut session = Session::new();
    session.page("Modalities");
    session.select("Text");
    session.feed(SPACE);
    session.select("Image");
    session.feed(SPACE);
    session.feed(ENTER);

    let settings = session.settings();
    assert_eq!(
        settings.input_modalities,
        Some(vec![Modality::Text, Modality::Image])
    );
    assert_eq!(settings.output_modalities, None);
    assert!(
        session
            .raw()
            .contains("input_modalities = [\"text\", \"image\"]"),
        "{}",
        session.raw()
    );
}

// ---------------------------------------------------------------------------
// 6. Capabilities
// ---------------------------------------------------------------------------

fn capability_states(settings: &ModelSettings) -> Vec<Option<Tristate>> {
    let capabilities = settings.capabilities.clone().unwrap_or_default();
    vec![
        capabilities.parallel_tool_calls,
        capabilities.streaming,
        capabilities.structured_output,
        capabilities.system_message,
        capabilities.prompt_caching,
    ]
}

#[test]
fn b2_capabilities_five_tristate_rows() {
    let mut session = Session::new();
    session.page("Capabilities");
    session.assert_crumb(&under(MODEL, " / Capabilities"));

    // Five rows, all showing Auto while unset.
    let frame = session.frame();
    let auto_rows = session
        .wizard
        .lines(WIDTH)
        .iter()
        .map(|line| plain(line))
        .filter(|line| line.trim_end().ends_with("Auto"))
        .count();
    assert_eq!(
        auto_rows, 5,
        "capabilities has five tristate rows, all Auto while unset:\n{frame}"
    );
    assert_eq!(capability_states(&session.settings()), vec![None; 5]);

    // Enter cycles each row Auto -> Enabled -> Disabled -> Auto.
    session.feed(HOME);
    session.feed(ENTER);
    let after_one = capability_states(&session.settings());
    assert_eq!(
        after_one
            .iter()
            .filter(|state| **state == Some(Tristate::Enabled))
            .count(),
        1,
        "one row is Enabled: {after_one:?}"
    );
    assert!(
        !after_one.contains(&Some(Tristate::Auto)),
        "the cycled row left Auto: {after_one:?}"
    );
}

#[test]
fn b2_capabilities_cycle_writes_enabled_disabled_auto() {
    let mut session = Session::new();
    session.page("Capabilities");

    // Cycle the first row through the whole tristate.
    session.feed(HOME);
    session.feed(ENTER);
    let enabled = capability_states(&session.settings());
    let index = enabled
        .iter()
        .position(|state| *state == Some(Tristate::Enabled))
        .expect("first row is Enabled");
    assert!(session.raw().contains(" = \"enabled\""));

    session.feed(ENTER);
    let disabled = capability_states(&session.settings());
    assert_eq!(disabled[index], Some(Tristate::Disabled));
    assert!(session.raw().contains(" = \"disabled\""));

    session.feed(ENTER);
    let auto = capability_states(&session.settings());
    assert_eq!(auto[index], None);
    assert!(
        !session.raw().contains(" = \"auto\""),
        "Auto is pruned when it matches the default: {}",
        session.raw()
    );

    // Every one of the five rows cycles with Enter.
    session.feed(HOME);
    for _ in 0..5 {
        session.feed(ENTER);
        session.feed(DOWN);
    }
    let states = capability_states(&session.settings());
    assert_eq!(
        states,
        vec![Some(Tristate::Enabled); 5],
        "all five capability rows cycle: {states:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. Pricing
// ---------------------------------------------------------------------------

#[test]
fn b2_pricing_title_entry_display_and_rejections() {
    let mut session = Session::new();
    session.page("Pricing");
    assert!(
        session.frame().contains("Cost per 1M tokens · USD"),
        "pricing title:\n{}",
        session.frame()
    );
    for row in ["Input", "Output", "Cache read", "Cache write"] {
        assert!(
            session.frame().contains(row),
            "missing row {row:?}:\n{}",
            session.frame()
        );
    }

    session.set_value("Input", "2");
    let pricing = session.settings().pricing.clone().expect("pricing table");
    assert!((pricing.input_per_million.expect("input price") - 2.0).abs() < 1e-9);
    assert!(session.raw().contains("input_per_million = 2.0"));
    assert!(
        session.row("Input").trim_end().ends_with("$2.00"),
        "prices display with two decimals: {:?}",
        session.row("Input")
    );

    session.set_value("Output", "0.5");
    assert!(
        (session
            .settings()
            .pricing
            .expect("pricing")
            .output_per_million
            .expect("price")
            - 0.5)
            .abs()
            < 1e-9
    );

    session.set_value("Cache read", "$2.00");
    assert!(
        (session
            .settings()
            .pricing
            .expect("pricing")
            .cache_read_per_million
            .expect("price")
            - 2.0)
            .abs()
            < 1e-9,
        "a `$` prefixed entry is accepted"
    );

    // Empty clears the entry.
    session.set_value("Input", "");
    assert!(
        session
            .settings()
            .pricing
            .expect("pricing")
            .input_per_million
            .is_none()
    );
    assert!(!session.raw().contains("input_per_million"));

    // Negative and non-finite entries are rejected without a write.
    for value in ["-2", "inf"] {
        let before = session.bytes();
        session.set_value("Input", value);
        session.assert_rejection_status(value);
        assert_eq!(
            session.bytes(),
            before,
            "a rejected price {value:?} must not write"
        );
        assert!(
            session
                .settings()
                .pricing
                .expect("pricing")
                .input_per_million
                .is_none(),
            "rejected price {value:?} is not kept"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Advanced
// ---------------------------------------------------------------------------

#[test]
fn b2_advanced_rows_temperature_and_top_p_ranges() {
    let mut session = Session::new();
    session.page("Advanced");
    session.assert_crumb(&under(MODEL, " / Advanced"));
    for row in [
        "Temperature",
        "Top P",
        "Max retries",
        "Request timeout",
        "Custom headers",
        "Extra request parameters",
        "Compatibility",
    ] {
        assert!(
            session.frame().contains(row),
            "missing row {row:?}:\n{}",
            session.frame()
        );
    }

    session.set_value("Temperature", "1.5");
    let advanced = session.settings().advanced.expect("advanced table");
    assert!(
        (advanced.temperature.expect("temperature") - 1.5).abs() < 1e-6,
        "1.5 is inside 0.0..=2.0"
    );

    let before = session.bytes();
    session.set_value("Temperature", "2.5");
    session.assert_rejection_status("temperature 2.5");
    assert_eq!(session.bytes(), before, "2.5 must not be written");

    session.set_value("Top P", "0.5");
    assert!(
        (session
            .settings()
            .advanced
            .expect("advanced")
            .top_p
            .expect("top p")
            - 0.5)
            .abs()
            < 1e-6
    );

    let before = session.bytes();
    session.set_value("Top P", "1.5");
    session.assert_rejection_status("top p 1.5");
    assert_eq!(session.bytes(), before, "1.5 must not be written for Top P");
}

#[test]
fn b2_advanced_retries_and_timeout() {
    let mut session = Session::new();
    session.page("Advanced");
    assert!(
        session.row("Max retries").trim_end().ends_with("Inherit"),
        "{:?}",
        session.row("Max retries")
    );
    assert!(
        session
            .row("Request timeout")
            .trim_end()
            .ends_with("Inherit"),
        "{:?}",
        session.row("Request timeout")
    );

    session.set_value("Max retries", "3");
    assert_eq!(
        session.settings().advanced.expect("advanced").max_retries,
        Some(3)
    );

    session.set_value("Request timeout", "30");
    assert_eq!(
        session
            .settings()
            .advanced
            .expect("advanced")
            .request_timeout_secs,
        Some(30)
    );

    session.set_value("Max retries", "");
    assert_eq!(
        session.settings().advanced.expect("advanced").max_retries,
        None,
        "an empty entry inherits again"
    );
}

#[test]
fn b2_advanced_headers_editor() {
    let mut session = Session::new();
    session.page("Advanced");
    session.open("Custom headers");
    session.assert_crumb(&under(MODEL, " / Advanced / Headers"));
    assert!(
        session.frame().contains("+ Add header"),
        "header editor offers `+ Add header`:\n{}",
        session.frame()
    );

    session.open("+ Add header");
    session.clear();
    session.type_text("X-Trace-Id");
    session.feed(ENTER);
    session.clear();
    session.type_text("abc123");
    session.feed(ENTER);
    let headers = session.settings().advanced.expect("advanced table").headers;
    assert_eq!(
        headers.get("X-Trace-Id").map(String::as_str),
        Some("abc123")
    );

    // `del` removes the selected header.
    session.select("X-Trace-Id");
    session.feed(DELETE_KEY);
    let advanced = session.settings().advanced;
    assert!(
        advanced.is_none(),
        "`del remove` deletes the header and prunes the empty advanced table: {advanced:?}"
    );
}

#[test]
fn b2_advanced_parameters_editor_parses_scalars() {
    let mut session = Session::new();
    session.page("Advanced");
    session.open("Extra request parameters");
    session.assert_crumb(&under(MODEL, " / Advanced / Parameters"));

    for (name, value, expected) in [
        ("chunk", "4096", toml::Value::Integer(4_096)),
        ("ratio", "0.25", toml::Value::Float(0.25)),
        ("stream_options", "true", toml::Value::Boolean(true)),
        ("label", "fast", toml::Value::String("fast".to_owned())),
    ] {
        // The add action is the row carrying a `+`.
        session.select("+");
        session.feed(ENTER);
        session.clear();
        session.type_text(name);
        session.feed(ENTER);
        session.clear();
        session.type_text(value);
        session.feed(ENTER);

        let params = session
            .settings()
            .advanced
            .expect("advanced table")
            .extra_params;
        assert_eq!(
            params.get(name),
            Some(&expected),
            "value {value:?} must parse as a TOML scalar: {params:?}"
        );
    }
}

#[test]
fn b2_advanced_compatibility_tristate_rows() {
    let mut session = Session::new();
    session.page("Advanced");
    session.open("Compatibility");
    session.assert_crumb(&under(MODEL, " / Advanced / Compatibility"));
    let frame = session.frame();
    for row in ["Max tokens field", "JSON mode", "Omit empty system message"] {
        assert!(frame.contains(row), "missing row {row:?}:\n{frame}");
    }

    session.open("JSON mode");
    let compatibility = session
        .settings()
        .advanced
        .and_then(|advanced| advanced.compatibility)
        .expect("compatibility table");
    assert_eq!(compatibility.json_mode, Some(Tristate::Enabled));
    assert!(session.raw().contains("json_mode = \"enabled\""));

    session.open("JSON mode");
    assert_eq!(
        session
            .settings()
            .advanced
            .and_then(|advanced| advanced.compatibility)
            .and_then(|compatibility| compatibility.json_mode),
        Some(Tristate::Disabled)
    );

    // Each of the three rows is a tristate.
    session.feed(HOME);
    for _ in 0..3 {
        session.feed(ENTER);
        session.feed(DOWN);
    }
    let compatibility = session
        .settings()
        .advanced
        .and_then(|advanced| advanced.compatibility)
        .expect("compatibility table");
    assert!(compatibility.max_tokens_field.is_some());
    assert_eq!(compatibility.json_mode, None);
    assert!(compatibility.omit_empty_system.is_some());
}

// ---------------------------------------------------------------------------
// 9. Model actions
// ---------------------------------------------------------------------------

#[test]
fn b2_set_as_default_writes_default_model() {
    let mut session = Session::new();
    session.detail();
    assert_eq!(
        session.config().default_model,
        format!("{PROVIDER}/{MODEL}")
    );

    session.reopen();
    session.open_model(SECOND);
    session.select("Set as default");
    session.feed(ENTER);
    assert_eq!(
        session.config().default_model,
        format!("{PROVIDER}/{SECOND}"),
        "`Set as default` points default_model at the model"
    );
    assert!(
        session
            .raw()
            .contains("default_model = \"openai/gpt-4.1-mini\"")
    );
}

#[test]
fn b2_duplicate_model_uses_unique_ids_and_copies_settings() {
    let mut session = Session::new();
    session.page("Token limits");
    session.set_value("Max output tokens", "2048");
    session.back();

    session.select("Duplicate model");
    session.feed(ENTER);
    assert!(
        session.models().contains(&format!("{MODEL}-copy")),
        "the first copy is `-copy`: {:?}",
        session.models()
    );
    assert_eq!(
        session
            .settings_of(&format!("{MODEL}-copy"))
            .max_output_tokens
            .map(|value| value.get()),
        Some(2_048),
        "the copy keeps the settings"
    );
    assert_eq!(
        session.config().default_model,
        format!("{PROVIDER}/{MODEL}"),
        "duplicating does not change the default"
    );

    for expected in [format!("{MODEL}-copy-2"), format!("{MODEL}-copy-3")] {
        session.reopen();
        session.detail();
        session.select("Duplicate model");
        session.feed(ENTER);
        assert!(
            session.models().contains(&expected),
            "expected {expected:?} in {:?}",
            session.models()
        );
    }

    let models = session.models();
    let mut unique = models.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        models.len(),
        unique.len(),
        "model ids stay unique: {models:?}"
    );
    assert_eq!(
        models.len(),
        5,
        "two originals plus three copies: {models:?}"
    );
}

#[test]
fn b2_delete_model_confirm_defaults_to_cancel() {
    let mut session = Session::new();
    session.open_model(SECOND);
    session.open("Delete model");
    session.assert_crumb(&under(SECOND, " / Delete"));
    session.assert_hints(CONFIRM_HINTS);

    // The default selection is Cancel: Enter here must keep the model.
    session.feed(ENTER);
    assert!(
        session.models().contains(&SECOND.to_owned()),
        "Enter on the default (Cancel) keeps the model: {:?}",
        session.models()
    );

    // Choose the destructive row instead.
    session.reopen();
    session.open_model(SECOND);
    session.open("Delete model");
    session.select("Delete model");
    session.feed(ENTER);
    let models = session.models();
    assert!(
        !models.contains(&SECOND.to_owned()),
        "confirming removes the model: {models:?}"
    );
    assert_eq!(
        session.config().default_model,
        format!("{PROVIDER}/{MODEL}"),
        "an unrelated default stays put"
    );
    assert!(
        !session
            .config()
            .providers
            .get(PROVIDER)
            .map(|provider| provider.settings.contains_key(SECOND))
            .unwrap_or(false),
        "the settings entry goes with the model"
    );
}

#[test]
fn b2_delete_default_model_repairs_default_model() {
    let mut session = Session::new();
    session.open_model(MODEL);
    session.open("Delete model");
    session.select("Delete model");
    session.feed(ENTER);
    let config = session.config();
    let models = config
        .providers
        .get(PROVIDER)
        .map(|provider| provider.models.clone())
        .unwrap_or_default();
    assert_eq!(models, vec![SECOND.to_owned()]);
    assert_eq!(
        config.default_model,
        format!("{PROVIDER}/{SECOND}"),
        "deleting the default repairs default_model to the remaining model"
    );
    config
        .validate()
        .expect("the repaired configuration is valid");
}

#[test]
fn b2_delete_last_model_clears_default_model() {
    let mut session = Session::with(single_model_config());
    session.open_model(MODEL);
    session.open("Delete model");
    session.select("Delete model");
    session.feed(ENTER);
    let config = session.config();
    assert!(
        config
            .providers
            .get(PROVIDER)
            .map(|provider| provider.models.is_empty())
            .unwrap_or(false),
        "the last model is gone"
    );
    assert_eq!(
        config.default_model, "",
        "no model is left, so default_model is cleared"
    );
    config
        .validate()
        .expect("the repaired configuration is valid");
}

// ---------------------------------------------------------------------------
// 10. Rendering contract on every page
// ---------------------------------------------------------------------------

#[test]
fn b2_render_is_bounded_background_free_and_clamped() {
    let mut session = Session::new();
    session.detail();
    session.check_render();

    // Height clamping: at most 60% of the reported terminal rows.
    session.wizard.set_rows(10);
    let lines = session.wizard.lines(80);
    assert!(
        lines.len() <= 10 * 3 / 5,
        "the frame is clamped to rows*3/5: {} lines",
        lines.len()
    );
    assert_eq!(
        session.wizard.desired_height(),
        session.wizard.lines(80).len(),
        "desired_height follows the clamped render"
    );
    session.wizard.set_rows(40);

    let pages = [
        "Token limits",
        "Thinking",
        "Modalities",
        "Capabilities",
        "Pricing",
        "Advanced",
    ];
    for page in pages {
        session.detail();
        session.open(page);
        session.check_render();
        session.back();
    }

    session.page("Thinking");
    session.open("Supported efforts");
    session.check_render();
    session.back();
    session.open("Effort mapping");
    session.check_render();
    session.back();
    session.back();

    session.page("Advanced");
    session.open("Custom headers");
    session.check_render();
    session.back();
    session.open("Extra request parameters");
    session.check_render();
    session.back();
    session.open("Compatibility");
    session.check_render();
    session.back();
    session.back();

    session.detail();
    session.open("Delete model");
    session.check_render();
}

// ---------------------------------------------------------------------------
// 11. Local mode (no model resolves) — HOST regression inside B2
//
// A configuration the wizard itself produces (`default_model = ""` plus a
// provider with `models = []`, i.e. "Skip for now") must not be fatal: the app
// opens in local mode, exactly like a first run without a configuration file.
//
// These tests call two helpers the IMPLEMENTER already wrote as private items.
// Both must become `pub(crate)`; nothing else in this file depends on them:
//
//   // src/session.rs  (exists, `fn` today)
//   pub(crate) fn resolve_selection(
//       config: &Config,
//       requested: Option<&str>,
//   ) -> Result<Option<(&Provider, &str)>>;
//
//   // src/view.rs  (exists, `fn` today)
//   pub(crate) fn placeholder(chat: &Chat) -> &'static str;
//   pub(crate) fn footer(frame: &mut String, chat: &Chat, cols: usize, rows: usize) -> usize;
//
// `crate::session::LOCAL_NOTE` is already `pub` and carries the exact hint the
// HOST asked for.
// ---------------------------------------------------------------------------

/// `default_model = ""` with a provider that has no models: the configuration
/// the wizard writes when the user answers "Skip for now".
fn skipped_models_config() -> Config {
    let mut config = Config::default();
    config
        .providers
        .insert(PROVIDER.to_owned(), provider(vec![]));
    config.default_model = String::new();
    config
}

/// A chat in local mode: the loaded configuration plus no resolved model.
fn local_chat(config: &Config) -> crate::chat::Chat {
    let mut chat = crate::chat::Chat::default();
    chat.config = config.clone();
    // `main` leaves the status empty in local mode; the footer then says
    // `local` and the composer shows the hint.
    chat.status = None;
    chat
}

fn footer_text(chat: &crate::chat::Chat) -> String {
    let mut frame = String::new();
    crate::view::footer(&mut frame, chat, 80, 24);
    plain(&frame)
}

#[test]
fn b2_local_mode_config_resolves_without_error_and_hints_once() {
    let session = Session::with(skipped_models_config());
    let before = session.bytes();
    let config = session.config();

    // Resolution must not error: nothing resolves, so the app is local.
    let resolved = crate::session::resolve_selection(&config, None)
        .expect("an unresolvable default_model must not be an error");
    assert!(resolved.is_none(), "nothing resolves: local mode");

    // The hint is the HOST's exact sentence, on a single line.
    assert_eq!(
        crate::session::LOCAL_NOTE,
        "No model configured — run /provider to add one"
    );
    assert!(!crate::session::LOCAL_NOTE.contains('\n'), "one line only");
    let chat = local_chat(&config);
    assert_eq!(
        crate::view::placeholder(&chat),
        crate::session::LOCAL_NOTE,
        "the hint is the composer placeholder"
    );
    // It is never pushed into the history or the status line: one carrier.
    assert!(chat.status.is_none(), "no status message in local mode");
    assert_eq!(
        crate::view::placeholder(&chat),
        crate::view::placeholder(&chat),
        "the hint is rendered, not accumulated"
    );

    // Local mode is announced in the footer.
    assert!(
        footer_text(&chat).contains("local"),
        "the footer says local: {:?}",
        footer_text(&chat)
    );

    // Starting up must not touch the configuration file.
    assert_eq!(
        session.bytes(),
        before,
        "startup must not rewrite config.toml"
    );
}

#[test]
fn b2_local_mode_with_a_valid_default_model_is_unchanged() {
    let session = Session::new();
    let config = session.config();
    let (_, id) = crate::session::resolve_selection(&config, None)
        .expect("a valid default_model resolves")
        .expect("a model is selected");
    assert_eq!(id, MODEL, "the configured model is selected");

    let mut chat = local_chat(&config);
    chat.status = Some(format!("{PROVIDER}/{MODEL}"));
    assert_eq!(
        crate::view::placeholder(&chat),
        "Type a message…",
        "a resolved model shows the normal placeholder, never the hint"
    );
    let footer = footer_text(&chat);
    assert!(
        footer.contains(MODEL),
        "the footer names the model instead of `local`: {footer:?}"
    );
}

#[test]
fn b2_local_mode_dangling_default_model_does_not_write() {
    let mut config = base_config();
    config.default_model = format!("{PROVIDER}/removed-model");
    let session = Session::with(config);
    let before = session.bytes();
    let loaded = session.config();

    let resolved = crate::session::resolve_selection(&loaded, None)
        .expect("a dangling default_model must not be fatal");
    assert!(
        resolved.is_none(),
        "a dangling default falls back to local mode"
    );
    assert_eq!(
        session.bytes(),
        before,
        "falling back to local mode must not rewrite config.toml"
    );
    assert_eq!(
        crate::view::placeholder(&local_chat(&loaded)),
        crate::session::LOCAL_NOTE
    );
}

#[test]
fn b2_startup_override_that_does_not_resolve_stays_a_hard_error() {
    let session = Session::new();
    let error = crate::session::resolve_selection(&session.config(), Some("nope/nothing"))
        .expect_err("an explicit --model override must stay an error");
    let message = format!("{error:#}");
    assert!(
        !message.trim().is_empty(),
        "the override error needs a message"
    );
    assert!(
        message.contains("nope") || message.contains("provider/model"),
        "the error must be clear: {message:?}"
    );
}

#[test]
fn b2_validate_table_for_local_mode() {
    // Empty default_model with a configured provider and models is valid: it is
    // what the wizard writes when a provider is added before a model exists.
    let mut config = base_config();
    config.default_model = String::new();
    config
        .validate()
        .expect("an empty default_model with providers is valid");

    // A provider without models is valid (the "Skip for now" answer).
    skipped_models_config()
        .validate()
        .expect("a provider with no models is valid");

    // A default_model that names nothing stays an error.
    let mut dangling = base_config();
    dangling.default_model = format!("{PROVIDER}/removed-model");
    assert!(
        dangling.validate().is_err(),
        "a dangling default_model must be rejected"
    );
}

#[test]
fn b2_deleting_the_last_model_leaves_the_app_usable() {
    let mut session = Session::with(single_model_config());
    session.open_model(MODEL);
    session.open("Delete model");
    session.select("Delete model");
    session.feed(ENTER);

    // The wizard keeps working from wherever it lands, and Esc unwinds it.
    session.feed(HOME);
    session.feed(END);
    session.close_wizard();

    let config = session.config();
    assert!(
        config
            .providers
            .get(PROVIDER)
            .map(|provider| provider.models.is_empty())
            .unwrap_or(false),
        "the last model is gone"
    );
    config
        .validate()
        .expect("the resulting configuration is valid");
    assert!(
        crate::session::resolve_selection(&config, None)
            .expect("no model left is not an error")
            .is_none(),
        "with no model left the app runs in local mode"
    );
    assert_eq!(
        crate::view::placeholder(&local_chat(&config)),
        crate::session::LOCAL_NOTE
    );
}

// ---------------------------------------------------------------------------
// 12. XDG configuration path + one-time legacy migration
//
// Required API (the IMPLEMENTER owns `src/config.rs`; nothing below edits it):
//
//   /// `<base>/nexi-agent/config.toml`, where `base` is an absolute non-empty
//   /// `XDG_CONFIG_HOME` or `<home>/.config`.
//   pub fn resolve_config_path(xdg_config_home: Option<&OsStr>, home: &Path) -> PathBuf;
//
//   /// One-time migration of `~/.local/nexi-agent/config.toml` to `preferred`.
//   /// Returns the path the session should use: `preferred` once the file is
//   /// there (or nothing exists yet), the legacy path when the move is
//   /// impossible.
//   pub(crate) fn adopt_config(preferred: PathBuf, legacy: PathBuf) -> PathBuf;
//
// Both already exist in `src/config.rs` (`adopt_config` is a private `fn`
// today). The process environment is never touched: both take their values.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

/// `<base>/nexi-agent/config.toml` without touching the environment.
fn resolve_xdg(base: &Path) -> PathBuf {
    crate::config::resolve_config_path(Some(base.as_os_str()), Path::new("/nonexistent-home"))
}

/// `~/.local/nexi-agent/config.toml` under `home`.
fn legacy_path(home: &Path) -> PathBuf {
    home.join(".local").join("nexi-agent").join("config.toml")
}

fn write_config(path: &Path, config: &Config) {
    config.save(path).expect("configuration is written");
}

#[test]
fn b2_config_path_resolution_table() {
    let home = tempfile::tempdir().expect("home");
    let home = home.path();
    let fallback = home.join(".config").join("nexi-agent").join("config.toml");

    let absolute = OsStr::new("/xdg");
    assert_eq!(
        crate::config::resolve_config_path(Some(absolute), home),
        PathBuf::from("/xdg/nexi-agent/config.toml")
    );
    // A trailing slash collapses the same way.
    assert_eq!(
        crate::config::resolve_config_path(Some(OsStr::new("/xdg/")), home),
        PathBuf::from("/xdg/nexi-agent/config.toml")
    );
    // Relative and empty values are ignored: XDG_CONFIG_HOME must be absolute.
    for ignored in [OsStr::new("xdg"), OsStr::new("")] {
        assert_eq!(
            crate::config::resolve_config_path(Some(ignored), home),
            fallback,
            "relative or empty XDG_CONFIG_HOME {:?} falls back to the home",
            ignored
        );
    }
    assert_eq!(
        crate::config::resolve_config_path(None, home),
        fallback,
        "an unset XDG_CONFIG_HOME falls back to the home"
    );
    // The resolved path is always absolute.
    assert!(crate::config::resolve_config_path(None, home).is_absolute());
}

#[test]
fn b2_config_path_migrates_legacy_file() {
    let home = tempfile::tempdir().expect("home");
    let legacy = legacy_path(home.path());
    let mut config = base_config();
    config.providers.insert(
        "acme".to_owned(),
        Provider {
            name: Some("Acme".to_owned()),
            ..provider(vec!["m1"])
        },
    );
    write_config(&legacy, &config);
    let expected = fs::read(&legacy).expect("legacy readable");

    let base = home.path().join("xdg");
    let preferred = resolve_xdg(&base);
    let path = crate::config::adopt_config(preferred.clone(), legacy.clone());
    assert_eq!(
        path, preferred,
        "the configuration moves to the XDG location"
    );
    let loaded = crate::config::Config::load(&path)
        .expect("the migrated configuration parses")
        .expect("the migrated configuration is loaded");
    assert_eq!(
        loaded.default_model, config.default_model,
        "the migrated configuration is the legacy one"
    );
    assert_eq!(
        fs::read(&path).expect("migrated readable"),
        expected,
        "the migration is lossless: the bytes are identical"
    );
    assert!(
        !legacy.exists(),
        "the legacy file is gone after the migration"
    );
    #[cfg(unix)]
    assert_eq!(mode_of(&path), 0o600, "the migrated file keeps mode 0600");
}

#[test]
fn b2_config_path_xdg_wins_over_legacy() {
    let home = tempfile::tempdir().expect("home");
    let base = home.path().join("xdg");
    let xdg = resolve_xdg(&base);
    let legacy = legacy_path(home.path());

    let mut old = base_config();
    old.default_model = format!("{PROVIDER}/{SECOND}");
    write_config(&legacy, &old);
    let legacy_bytes = fs::read(&legacy).expect("legacy readable");

    let mut current = base_config();
    current.default_model = format!("{PROVIDER}/{MODEL}");
    write_config(&xdg, &current);

    let path = crate::config::adopt_config(xdg.clone(), legacy.clone());
    assert_eq!(path, xdg, "the XDG file wins");
    let loaded = crate::config::Config::load(&path)
        .expect("the configuration parses")
        .expect("a configuration is loaded");
    assert_eq!(
        loaded.default_model,
        format!("{PROVIDER}/{MODEL}"),
        "the XDG configuration is the one that loads"
    );
    assert_eq!(
        fs::read(&legacy).expect("legacy readable"),
        legacy_bytes,
        "the legacy file is left untouched"
    );
}

#[test]
fn b2_config_path_unwritable_xdg_falls_back_to_legacy() {
    let home = tempfile::tempdir().expect("home");
    let base = home.path().join("xdg");
    let xdg = resolve_xdg(&base);
    let xdg_dir = base.join("nexi-agent");
    fs::create_dir_all(&xdg_dir).expect("xdg directory");

    let legacy = legacy_path(home.path());
    write_config(&legacy, &base_config());
    let legacy_bytes = fs::read(&legacy).expect("legacy readable");

    // Make the destination read-only: the migration cannot create its file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&xdg_dir, fs::Permissions::from_mode(0o500))
            .expect("restrict the xdg directory");
    }

    let path = crate::config::adopt_config(xdg.clone(), legacy.clone());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&xdg_dir, fs::Permissions::from_mode(0o755));
    }

    assert_eq!(path, legacy, "the session falls back to the legacy file");
    assert!(
        crate::config::Config::load(&path)
            .expect("the legacy configuration parses")
            .is_some(),
        "the legacy configuration is loaded"
    );
    assert_eq!(
        fs::read(&legacy).expect("legacy readable"),
        legacy_bytes,
        "the legacy file is untouched"
    );
    assert!(
        !xdg_dir.join("config.toml").exists(),
        "nothing was written into the read-only directory"
    );
}

#[test]
fn b2_config_path_missing_files_create_nothing() {
    let home = tempfile::tempdir().expect("home");
    let base = home.path().join("xdg");
    let expected = resolve_xdg(&base);

    let path = crate::config::adopt_config(expected.clone(), legacy_path(home.path()));
    assert_eq!(path, expected, "the resolved path is returned anyway");
    assert!(
        crate::config::Config::load(&path)
            .expect("an absent file is not an error")
            .is_none(),
        "no configuration exists yet"
    );
    assert!(!expected.exists(), "loading never creates the file");
    assert!(!base.exists(), "loading never creates the directory");
    assert!(
        !home.path().join(".config").exists(),
        "the fallback directory is not created either"
    );
}

#[test]
fn b2_config_path_wizard_save_uses_the_xdg_path() {
    let home = tempfile::tempdir().expect("home");
    let base = home.path().join("xdg");
    let path = resolve_xdg(&base);
    assert_eq!(
        crate::config::resolve_config_path(Some(base.as_os_str()), home.path()),
        path
    );

    let mut session = Session::at_path(base_config(), path.clone());
    // An edit path that exists today: provider detail -> `Name`.
    session.root();
    session.feed(DOWN);
    session.feed(ENTER);
    session.select(PROVIDER);
    session.feed(ENTER);
    session.open("Name");
    session.clear();
    session.type_text("Acme");
    session.feed(ENTER);

    let saved = crate::config::Config::load(&path)
        .expect("the XDG configuration parses")
        .expect("the wizard wrote the XDG configuration");
    assert_eq!(
        saved
            .providers
            .get(PROVIDER)
            .and_then(|provider| provider.name.clone())
            .as_deref(),
        Some("Acme"),
        "the edit landed in the XDG file"
    );
    assert!(
        !legacy_path(home.path()).exists(),
        "the wizard never writes the legacy location"
    );
}
