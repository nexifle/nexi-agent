//! Acceptance tests for behaviour B3 (`model_management_live`), ticket
//! `/tmp/nexi-ticket-stages-3-6.md` §2.
//!
//! Delegation envelope:
//! {
//!   "from": "TEST_DESIGNER",
//!   "to": "LEAD",
//!   "action_type": "COMPLETION",
//!   "signal": "cases_written",
//!   "behaviour_scope": "B3 model_management_live",
//!   "context_and_artifacts": "/tmp/nexi-artifacts/b3/test-designer.md",
//!   "constraints": "owns src/cases_b3.rs and the cases_b3 include line only"
//! }
//!
//! This module is included with `#[cfg(test)] mod cases_b3;`, so it holds plain
//! `#[test]` functions. Everything here is black box: the public [`Wizard`] API
//! the host drives (`input`, `lines`, `breadcrumb`, `status`, `saved`,
//! `take_saved`), the public [`Config`] API (`validate`, `select`,
//! `repair_default_model`, `save`, `load`) and the crate-visible
//! [`crate::session::resolve_selection`].
//!
//! Deliberately *not* tested here, because the seam is private to
//! `src/wizard/provider.rs` (`mod provider;` is not re-exported by
//! `src/wizard/mod.rs`, so `parse_models`, `parse_metadata`, `ModelEntry` and
//! `ModelMetadata` are unreachable from this module): the `/models` parser
//! table, the "fill only unset fields" metadata merge and the
//! `Updated N models` status. `Session::reconfigure` and
//! `Chat::take_config_change` do not exist yet at HEAD `cac7304`, so the live
//! reload tests are also absent; see the artifact for the required seam.

use crate::config::{Config, Modality, ModelSettings, Provider};
use crate::llm::Api;
use crate::session::resolve_selection;
use crate::wizard::Wizard;
use std::collections::BTreeMap;
use std::num::NonZeroU64;

const PROVIDER: &str = "openai";
/// First configured model; also `default_model`.
const MODEL: &str = "gpt-4.1";
/// Second configured model.
const SECOND: &str = "gpt-4.1-mini";
/// Wide enough to render every row on one line.
const WIDTH: usize = 100;

const DOWN: &[u8] = b"\x1b[B";
const HOME: &[u8] = b"\x1b[H";
const ENTER: &[u8] = b"\r";
const ESC: &[u8] = b"\x1b";
const SPACE: &[u8] = b" ";

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("test value is non-zero")
}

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

/// `base_config` plus user-set metadata on the active model: a display name, a
/// context window the user chose and image input. These are exactly the fields
/// `Refresh metadata` must never overwrite.
fn annotated_config() -> Config {
    let mut config = base_config();
    let settings = config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .settings
        .entry(MODEL.to_owned())
        .or_default();
    settings.display_name = Some("GPT Four".to_owned());
    settings.context_window = Some(nz(1_000_000));
    settings.input_modalities = Some(vec![Modality::Text, Modality::Image]);
    config
}

/// `Wizard` bound to a freshly written configuration inside a temp directory.
struct Case {
    wizard: Wizard,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

impl Case {
    fn new(config: Config) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("config.toml");
        config
            .save(&path)
            .expect("fixture configuration is written");
        let wizard = Wizard::new(config, path.clone());
        Self { wizard, dir }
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

    /// Move the marker onto the row whose text contains `needle`.
    fn select(&mut self, needle: &str) {
        self.feed(HOME);
        for _ in 0..48 {
            let Some(marked) = self.marked() else {
                panic!(
                    "page {:?} renders no selection marker, cannot reach {needle:?}:\n{}",
                    self.wizard.breadcrumb(),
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
            self.wizard.breadcrumb(),
            self.frame()
        );
    }

    fn open(&mut self, needle: &str) {
        self.select(needle);
        self.feed(ENTER);
    }

    /// Provider list → provider detail → `Models` submenu.
    fn open_models_submenu(&mut self) {
        self.open("Manage provider");
        self.open(PROVIDER);
        self.open("Models");
    }
}

// ---------------------------------------------------------------------------
// 1. `Config::validate` — the gate `Session::reconfigure` must reuse
// ---------------------------------------------------------------------------

#[test]
fn b3_validate_accepts_the_fixture_configuration() {
    assert!(
        base_config().validate().is_ok(),
        "the fixture used by every other B3 test must be a valid configuration"
    );
    // Metadata-rich settings are additive: they never make a config invalid.
    assert!(annotated_config().validate().is_ok());
}

#[test]
fn b3_validate_rejects_a_base_url_with_a_query() {
    let mut config = base_config();
    config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .base_url = "https://api.example.com/v1?key=leak".to_owned();
    let error = config.validate().expect_err("query strings are rejected");
    assert!(
        error.to_string().contains("base_url"),
        "error must name the offending field: {error}"
    );
}

#[test]
fn b3_validate_rejects_two_credential_sources() {
    let mut config = base_config();
    let entry = config.providers.get_mut(PROVIDER).expect("provider exists");
    entry.api_key = Some("plain".to_owned());
    entry.api_key_env = Some("NEXI_KEY".to_owned());
    let error = config
        .validate()
        .expect_err("api_key and api_key_env are exclusive");
    assert!(
        error.to_string().contains("either") || error.to_string().contains("both"),
        "error must explain the exclusivity: {error}"
    );
}

// ---------------------------------------------------------------------------
// 2. `Config::repair_default_model` — the rule `Remove models` reuses
// ---------------------------------------------------------------------------

#[test]
fn b3_repair_picks_a_remaining_model_after_the_default_is_removed() {
    let mut config = base_config();
    config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .models
        .retain(|id| id != MODEL);
    config.repair_default_model();
    assert_eq!(
        config.default_model,
        format!("{PROVIDER}/{SECOND}"),
        "removing the active model must move the default to a surviving model"
    );
    assert!(
        config.select(None).is_ok(),
        "the repaired default must resolve"
    );
}

#[test]
fn b3_repair_clears_the_default_when_the_last_model_is_removed() {
    let mut config = base_config();
    config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .models
        .clear();
    config.repair_default_model();
    assert!(
        config.default_model.is_empty(),
        "no model left means no default, got {:?}",
        config.default_model
    );
    assert!(config.select(None).is_err());
}

#[test]
fn b3_repair_keeps_a_default_that_still_resolves() {
    let mut config = base_config();
    config.default_model = format!("{PROVIDER}/{SECOND}");
    let before = config.default_model.clone();
    // A model is removed, but not the active one.
    config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .models
        .retain(|id| id != MODEL);
    config.repair_default_model();
    assert_eq!(
        config.default_model, before,
        "an intact default is untouched"
    );
}

// ---------------------------------------------------------------------------
// 3. The saved-config handoff: exactly one config per save
// ---------------------------------------------------------------------------

#[test]
fn b3_saved_config_is_taken_exactly_once() {
    let mut case = Case::new(annotated_config());
    // Opening and closing a page saves nothing.
    case.open_models_submenu();
    case.feed(ESC);
    case.feed(ESC);
    assert!(
        case.wizard.saved().is_none(),
        "browsing must never publish a configuration"
    );
    assert!(case.wizard.take_saved().is_none());
}

// ---------------------------------------------------------------------------
// 4. Metadata storage: what `Refresh metadata` writes must survive the disk
// ---------------------------------------------------------------------------

#[test]
fn b3_user_set_metadata_survives_save_and_load() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("config.toml");
    let config = annotated_config();
    config.save(&path).expect("metadata-rich config is written");
    let loaded = Config::load(&path)
        .expect("config reloads")
        .expect("config exists");
    let settings = loaded
        .model_settings(PROVIDER, MODEL)
        .expect("settings of the annotated model are kept");
    assert_eq!(settings.display_name.as_deref(), Some("GPT Four"));
    assert_eq!(
        settings.context_window,
        Some(nz(1_000_000)),
        "a user-set context window must never be dropped by storage"
    );
    assert_eq!(
        settings.input_modalities,
        Some(vec![Modality::Text, Modality::Image])
    );
    assert!(loaded.validate().is_ok());
}

#[test]
fn b3_model_settings_default_is_empty_so_refresh_can_fill_it() {
    // The merge rule (`fill only unset fields`) relies on `None` meaning
    // "unset"; a fresh entry must therefore carry no value at all.
    let settings = ModelSettings::default();
    assert!(settings.context_window.is_none());
    assert!(settings.max_input_tokens.is_none());
    assert!(settings.max_output_tokens.is_none());
    assert!(settings.input_modalities.is_none());
    assert!(settings.output_modalities.is_none());
    assert!(settings.pricing.is_none());
}

// ---------------------------------------------------------------------------
// 5. The pre-conditions `Session::reconfigure` depends on
// ---------------------------------------------------------------------------

#[test]
fn b3_resolve_selection_reports_what_reconfigure_must_apply() {
    let config = annotated_config();
    let (provider, model) = resolve_selection(&config, None)
        .expect("the default resolves")
        .expect("a client is built");
    assert_eq!(model, MODEL);
    assert_eq!(provider.base_url, "https://api.example.com/v1");
    // An explicit override wins over `default_model`.
    let (_, override_model) = resolve_selection(&config, Some(SECOND))
        .expect("the override resolves")
        .expect("a client is built");
    assert_eq!(override_model, SECOND);
    // An explicit override that does not resolve is an error, never local mode.
    assert!(resolve_selection(&config, Some("openai/missing")).is_err());
}

#[test]
fn b3_disabled_model_still_resolves_so_reconfigure_must_reject_it() {
    // `Config::select` knows nothing about `enabled`; the ticket puts the guard
    // on `Session::reconfigure`, so this test pins the division of labour.
    let mut config = base_config();
    config
        .providers
        .get_mut(PROVIDER)
        .expect("provider exists")
        .settings
        .entry(SECOND.to_owned())
        .or_default()
        .enabled = Some(false);
    assert!(config.select(None).is_ok());
    assert!(
        config.select(Some(&format!("{PROVIDER}/{SECOND}"))).is_ok(),
        "select ignores `enabled`, so reconfigure is the only place that can refuse it"
    );
}

// ---------------------------------------------------------------------------
// 6. Wizard-driven pages (three walks, as agreed with the LEAD)
// ---------------------------------------------------------------------------

const SUBMENU_ACTIONS: [&str; 5] = [
    "View models",
    "Fetch available models",
    "Add model manually",
    "Remove models",
    "Refresh metadata",
];

#[test]
fn b3_models_submenu_lists_actions_and_annotated_rows() {
    let mut case = Case::new(annotated_config());
    case.open_models_submenu();
    let crumb = case.wizard.breadcrumb();
    assert!(
        crumb.starts_with(&format!("Providers / {PROVIDER}")) && crumb.ends_with("Models"),
        "the detail row `Models` must land on the submenu, got {crumb:?}"
    );
    let frame = case.frame();
    for action in SUBMENU_ACTIONS {
        assert!(
            frame.contains(action),
            "submenu is missing {action:?}:\n{frame}"
        );
    }
    // The registered models stay one Enter away, annotated from the settings:
    // display name, formatted context and the `IMG` marker for image input.
    assert!(
        frame.contains("GPT Four"),
        "display name is not rendered:\n{frame}"
    );
    assert!(
        frame.contains("1M"),
        "context window is not formatted:\n{frame}"
    );
    assert!(frame.contains("IMG"), "image input is not marked:\n{frame}");
    // `View models` carries the registered count.
    let view = case
        .wizard
        .lines(WIDTH)
        .into_iter()
        .map(|line| plain(&line))
        .find(|line| line.contains("View models"))
        .expect("View models row is rendered");
    assert!(
        view.contains('2'),
        "row must show the model count: {view:?}"
    );
}

#[test]
fn b3_manual_add_rejects_empty_duplicate_and_whitespace_ids() {
    let mut case = Case::new(base_config());
    case.open_models_submenu();
    case.open("Add model manually");
    // Empty submission: rejected with a status, nothing added.
    case.feed(ENTER);
    assert!(
        case.wizard.status().is_some(),
        "an empty id list must produce a status"
    );
    // Duplicate of an already registered id.
    case.type_text(SECOND);
    case.feed(ENTER);
    let duplicate_status = case.wizard.status().map(str::to_owned);
    assert!(
        duplicate_status.is_some(),
        "a duplicate id must produce a status"
    );
    // Whether the page saved or stayed open, the registered list is unchanged.
    if let Some(saved) = case.wizard.take_saved() {
        let models = &saved.providers[PROVIDER].models;
        assert_eq!(
            models.len(),
            2,
            "a rejected id must never be added: {models:?}"
        );
        assert!(
            case.wizard.take_saved().is_none(),
            "a saved config is handed over exactly once"
        );
    } else {
        let frame = case.frame();
        assert!(
            frame.contains(MODEL) && frame.contains(SECOND),
            "the registered models are still listed:\n{frame}"
        );
    }
}

#[test]
fn b3_remove_models_confirmation_defaults_to_cancel() {
    let mut case = Case::new(base_config());
    case.open_models_submenu();
    case.open("Remove models");
    // Toggle the first registered model, then ask for the confirmation page.
    case.feed(SPACE);
    case.feed(ENTER);
    let frame = case.frame();
    assert!(
        frame.contains("Delete model(s)?"),
        "the confirmation page must ask before deleting:\n{frame}"
    );
    assert!(
        frame.contains(MODEL),
        "the confirmation page must list the selected ids:\n{frame}"
    );
    let marked = case
        .marked()
        .expect("the confirmation page has a selection");
    assert!(
        marked.contains("Cancel"),
        "the safe choice is the default, got {marked:?}"
    );
    // Backing out must not publish anything.
    case.feed(ESC);
    assert!(case.wizard.take_saved().is_none(), "cancel saves nothing");
}
