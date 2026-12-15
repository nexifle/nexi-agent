//! Provider pages: the `Add provider` flow (behaviour B4a).
//!
//! Every page is pushed onto [`Wizard::pages`] with [`Wizard::push`]; the form
//! state itself lives in [`ProviderFlow`] on the wizard, so popping a page and
//! coming back restores exactly what the user typed. `Esc` pops one page; on
//! the first page of the flow it returns to the root menu (the flow state is
//! kept, so re-entering the flow resumes where it was).
//!
//! Nothing is written to disk before `Save provider`. The inline API key never
//! leaves [`SecretInput`]: it is only read by `save_provider` and rendered as
//! `•` masks, so it cannot leak into frames, hints, status lines or `Debug`.
//!
//! `Fetch available models` runs on a worker thread: entering the page spawns
//! it, [`Wizard::poll`] drains the reply, and `Esc` bumps a generation counter
//! so a late reply from an abandoned request can never touch the UI. The API
//! key only ever travels from [`SecretInput`] into the request builder on the
//! worker thread; it is never rendered, logged or put into an error string.

use super::components::{
    Confirm, MultiRow, MultiSelect, Row, RowView, SecretInput, Select, SettingsList, SettingsRow,
    TextInput, fit, pad, width_of,
};
use super::{Key, Page, Wizard, row_line};
use crate::config::{
    Advanced, Budget, Capabilities, Compatibility, Config, Effort, EffortValue, Modality,
    ModelSettings, Pricing, Provider, RequestFormat, Thinking, Tristate, validate_base_url,
};
use crate::llm::Api;
use reqwest::{
    blocking::Client,
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

/// Protocol choices, in display order; the second element is the config
/// spelling parsed through [`Api::from_str`].
const PROTOCOLS: [(&str, &str); 2] = [
    ("OpenAI Chat Completions", "chat-completions"),
    ("OpenAI Responses API", "responses"),
];

/// Rows visible in a scrolling list (the add flow never needs more).
const VISIBLE: usize = 8;

/// First row of a list page body, 1-based, after title/blank/label/blank.
const LIST_TOP: usize = 5;

/// First action row of the review page, 1-based (that page has no label line).
const REVIEW_TOP: usize = 9;

/// 1-based row of the first model row on the success page: title, search row.
const SUCCESS_TOP: usize = 4;

/// 1-based row of the first failure action: title, error, blank.
const FAILURE_TOP: usize = 6;

/// Provider rows visible on the `Manage provider` list.
const MANAGE_VISIBLE: usize = 8;

/// Rows of the provider detail settings list (6 fields + 3 commands).
const DETAIL_VISIBLE: usize = 9;

/// Model rows visible on the read-only `View models` page.
const MODEL_VISIBLE: usize = 8;

/// Row of the detail list that carries the first command.
const DETAIL_FIRST_ACTION: usize = 6;

/// Border text of the shared add-flow pages.
const CRUMB: &str = "Providers / Add";

/// Breadcrumb of the model-fetch page.
const FETCH_CRUMB: &str = "Providers / Add / Models";

/// Spinner frames. The frame shown is a pure function of the wizard's tick
/// counter, never of wall-clock time, so tests can assert the exact glyph.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Timeout of the model-list request. Short on purpose: the page is
/// interactive and a hung server must not freeze the user forever.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Timeout of the `Test connection` request: the user is waiting on a
/// status line, so give up quickly.
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Header rows visible on the `Headers` sub-page (headers + add action).
const HEADER_VISIBLE: usize = 9;

/// First action row of the `Delete provider` selection list: title + blank.
const DELETE_TOP: usize = 3;

/// Rows of the delete confirmation that carry a selectable action.
const CONFIRM_TOP: usize = 6;

/// Mask shown instead of an inline API key. A fixed run of bullets keeps the
/// secret's length out of the frame as well.
const BULLETS: &str = "••••••••••••";

/// Rows visible on the reasoning effort multi-select.
const EFFORT_VISIBLE: usize = 7;

/// Rows visible on the header and parameter editors.
const KEY_ROW_VISIBLE: usize = 9;

/// Index of the first action row of the model detail list (after the five
/// value rows).
const MODEL_DETAIL_ACTION: usize = 5;

/// 1-based terminal row of the first `Cancel` / `Delete model` action.
const DELETE_MODEL_TOP: usize = 6;

/// Rows of the modality picker: five input plus four output modalities.
const MODALITY_ROWS: usize = 9;

/// Row of the modality picker that starts the `Output` section.
const MODALITY_OUTPUT: usize = 5;

/// Title line of the pricing page.
const PRICING_TITLE: &str = "Cost per 1M tokens · USD";

/// Hints of the model detail family (every page is a settings list).
const MODEL_HINTS: &str = "↑↓ select    enter edit    esc back";

/// Hints of the header/parameter editors, which also remove rows.
const KEY_HINTS: &str = "↑↓ select    enter edit    del remove    esc back";

/// Hints of the multi-select pages.
const MULTI_HINTS: &str = "↑↓ select    space toggle    enter save    esc back";

/// Hints of the delete confirmation.
const CONFIRM_HINTS: &str = "↑↓ select    enter confirm    esc back";

/// Modalities a model can accept, in display order.
const INPUT_MODALITIES: [Modality; 5] = [
    Modality::Text,
    Modality::Image,
    Modality::Audio,
    Modality::Video,
    Modality::File,
];

/// Modalities a model can produce, in display order.
const OUTPUT_MODALITIES: [Modality; 4] = [
    Modality::Text,
    Modality::Image,
    Modality::Audio,
    Modality::Video,
];

/// Status messages of the four token limit rows, in row order.
const LIMIT_MESSAGES: [&str; 4] = [
    "Context window saved",
    "Max input tokens saved",
    "Max output tokens saved",
    "Default output limit saved",
];

/// Breadcrumb, step counter, muted title and hints of one provider page.
pub(crate) struct Frame {
    pub crumb: String,
    pub step: Option<&'static str>,
    pub label: Option<&'static str>,
    pub hints: &'static str,
}

/// `Some` for every page owned by the provider flow.
///
/// The model-fetch page picks its hints from the async state, hence the flow
/// argument. The manage pages need the config for the provider display names.
pub(crate) fn frame(page: &Page, flow: &ProviderFlow, config: &Config) -> Option<Frame> {
    if let Some(frame) = manage_frame(page, config) {
        return Some(frame);
    }
    if *page == Page::AddFetch {
        return Some(Frame {
            crumb: FETCH_CRUMB.to_owned(),
            step: Some("5/6"),
            label: None,
            hints: flow.fetch_state.hints(),
        });
    }
    let (step, label, hints) = match page {
        Page::AddProtocol => (
            None,
            Some("Select API protocol"),
            "↑↓ select    enter continue    esc back",
        ),
        Page::AddName => (
            Some("2/6"),
            Some("Provider name"),
            "enter continue    esc back",
        ),
        Page::AddBaseUrl => (Some("3/6"), Some("Base URL"), "enter continue    esc back"),
        Page::AddAuth => (
            Some("4/6"),
            Some("Authentication"),
            "enter select    esc back",
        ),
        Page::AddKey => (Some("4/6"), Some("API key"), "enter continue    esc back"),
        Page::AddEnvVar => (
            Some("4/6"),
            Some("Environment variable"),
            "enter continue    esc back",
        ),
        Page::AddModels => (
            Some("5/6"),
            Some("Add models"),
            "↑↓ select    enter continue    esc back",
        ),
        Page::AddModelsManual => (
            Some("5/6"),
            Some("Add models manually"),
            "enter add    esc back",
        ),
        Page::AddReview => (Some("6/6"), None, "enter confirm    esc back"),
        Page::UnsavedChanges => (
            None,
            Some("Discard unsaved changes?"),
            "enter confirm    esc back",
        ),
        _ => return None,
    };
    Some(Frame {
        crumb: CRUMB.to_owned(),
        step,
        label,
        hints,
    })
}

/// Breadcrumb/title/hints of the `Manage provider` family.
fn manage_frame(page: &Page, config: &Config) -> Option<Frame> {
    let (crumb, label, hints) = match page {
        Page::Manage => (
            "Providers / Manage".to_owned(),
            None,
            "↑↓ select    enter open    esc back",
        ),
        Page::Detail(id) => (
            format!("Providers / {}", detail_name(config, id)),
            None,
            "↑↓ select    enter edit    esc back",
        ),
        Page::DetailName(id) => (
            format!("Providers / {} / Name", detail_name(config, id)),
            Some("Provider name"),
            "enter save    esc back",
        ),
        Page::DetailProtocol(id) => (
            format!("Providers / {} / Protocol", detail_name(config, id)),
            Some("Select API protocol"),
            "↑↓ select    enter continue    esc back",
        ),
        Page::DetailBaseUrl(id) => (
            format!("Providers / {} / Base URL", detail_name(config, id)),
            Some("Base URL"),
            "enter save    esc back",
        ),
        Page::DetailAuth(id) => (
            format!("Providers / {} / Authentication", detail_name(config, id)),
            None,
            "enter select    esc back",
        ),
        Page::DetailApiKey(id) => (
            format!(
                "Providers / {} / Authentication / API key",
                detail_name(config, id)
            ),
            Some("API key"),
            "enter save    esc back",
        ),
        Page::DetailEnvVar(id) => (
            format!(
                "Providers / {} / Authentication / Environment variable",
                detail_name(config, id)
            ),
            Some("Environment variable"),
            "enter save    esc back",
        ),
        Page::DetailHeaders(id) => (
            format!("Providers / {} / Headers", detail_name(config, id)),
            None,
            "enter edit    del remove    esc back",
        ),
        Page::DetailHeaderName { id, .. } => (
            format!("Providers / {} / Headers / Name", detail_name(config, id)),
            Some("Header name"),
            "enter save    esc back",
        ),
        Page::DetailHeaderValue { id, .. } => (
            format!("Providers / {} / Headers / Value", detail_name(config, id)),
            Some("Header value"),
            "enter save    esc back",
        ),
        Page::DeletePick => (
            "Providers / Delete".to_owned(),
            None,
            "↑↓ select    enter continue    esc back",
        ),
        Page::DeleteConfirm { id } => (
            "Delete provider?".to_owned(),
            None,
            if config.providers.contains_key(id) {
                "enter confirm    esc back"
            } else {
                "esc back"
            },
        ),
        Page::Models(id) => (
            format!("Providers / {} / View models", detail_name(config, id)),
            Some("View models"),
            "↑↓ select    enter open    esc back",
        ),
        Page::ModelDetail { id, model } => (model_crumb(config, id, model, ""), None, MODEL_HINTS),
        Page::ModelLimits { id, model } => (
            model_crumb(config, id, model, "Token limits"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelThinking { id, model } => (
            model_crumb(config, id, model, "Thinking"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelEfforts { id, model } => (
            model_crumb(config, id, model, "Thinking / Efforts"),
            None,
            MULTI_HINTS,
        ),
        Page::ModelMapping { id, model } => (
            model_crumb(config, id, model, "Thinking / Mapping"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelModalities { id, model } => (
            model_crumb(config, id, model, "Modalities"),
            None,
            MULTI_HINTS,
        ),
        Page::ModelCapabilities { id, model } => (
            model_crumb(config, id, model, "Capabilities"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelPricing { id, model } => (
            model_crumb(config, id, model, "Pricing"),
            Some(PRICING_TITLE),
            MODEL_HINTS,
        ),
        Page::ModelAdvanced { id, model } => (
            model_crumb(config, id, model, "Advanced"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelHeaders { id, model } => (
            model_crumb(config, id, model, "Advanced / Headers"),
            None,
            KEY_HINTS,
        ),
        Page::ModelParams { id, model } => (
            model_crumb(config, id, model, "Advanced / Parameters"),
            None,
            KEY_HINTS,
        ),
        Page::ModelCompatibility { id, model } => (
            model_crumb(config, id, model, "Advanced / Compatibility"),
            None,
            MODEL_HINTS,
        ),
        Page::ModelDelete { id, model } => (
            model_crumb(config, id, model, "Delete"),
            None,
            CONFIRM_HINTS,
        ),
        _ => return None,
    };
    Some(Frame {
        crumb,
        step: None,
        label,
        hints,
    })
}

/// How the provider authenticates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AuthChoice {
    /// Inline secret written to `api_key`.
    #[default]
    Key,
    /// Name of an environment variable written to `api_key_env`.
    Env,
    /// No credentials at all.
    None,
}

/// Async state of the model-fetch page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum FetchState {
    /// Request in flight; the spinner is drawn from the wizard tick.
    #[default]
    Loading,
    /// Models parsed and shown in the searchable multi-select list.
    Ready,
    /// Human readable status text, e.g. `401 Unauthorized`.
    Failed(String),
}

impl FetchState {
    fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    fn error(&self) -> Option<&str> {
        match self {
            Self::Failed(error) => Some(error),
            _ => None,
        }
    }

    /// Hints of the page in this state.
    fn hints(&self) -> &'static str {
        match self {
            Self::Loading => "esc cancel",
            Self::Ready => "space toggle    enter add    esc back",
            Self::Failed(_) => "↑↓ select    enter confirm    esc back",
        }
    }
}

/// One model advertised by `GET {base_url}/models`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEntry {
    id: String,
    /// `context_length` / `context_window`, when the server reports one.
    context: Option<u64>,
}

/// What the worker thread sends back. It carries the generation of the request
/// that produced it and never any secret material.
#[derive(Debug)]
struct FetchReply {
    generation: u64,
    result: Result<Vec<ModelEntry>, String>,
}

/// In-flight request. Dropping it drops the receiver; the worker's `send` then
/// fails silently instead of panicking.
struct FetchJob {
    generation: u64,
    rx: Receiver<FetchReply>,
}

/// In-flight `Test connection` request. Same contract as [`FetchJob`].
struct TestJob {
    generation: u64,
    rx: Receiver<FetchReply>,
}

impl fmt::Debug for TestJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestJob")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FetchJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchJob")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Everything the worker needs, resolved from the add flow before spawning.
/// Deliberately not `Debug`: it holds the API key.
struct FetchRequest {
    base_url: String,
    key: Option<String>,
    headers: BTreeMap<String, String>,
    timeout: Duration,
}

impl FetchRequest {
    fn url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        format!("{base}/models")
    }

    /// Blocking request; runs only on the worker thread.
    fn run(self) -> Result<Vec<ModelEntry>, String> {
        let http = Client::builder()
            .timeout(self.timeout)
            .redirect(Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = http
            .get(self.url())
            .headers(custom_headers(&self.headers, self.key.is_some())?);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = match request.send() {
            Ok(response) => response,
            // `reqwest` errors are built from the URL and the transport, never
            // from a header value, so this string is safe to show.
            Err(error) => return Err(error.to_string()),
        };
        let status = response.status();
        if !status.is_success() {
            // Real status text, e.g. `401 Unauthorized`.
            return Err(status.to_string());
        }
        let body = response.text().map_err(|error| error.to_string())?;
        let value: Value = serde_json::from_str(&body)
            .map_err(|_| "The server did not return a model list".to_owned())?;
        Ok(parse_models(&value))
    }
}

/// Apply the custom headers configured for the provider, mirroring
/// `Llm::new`: a resolved API key is authoritative, so a configured
/// `Authorization` header is dropped in favour of the bearer token.
fn custom_headers(
    headers: &BTreeMap<String, String>,
    key_resolved: bool,
) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if key_resolved && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("Invalid header name: {name}"))?;
        let value =
            HeaderValue::from_str(value).map_err(|_| format!("Invalid value for header {name}"))?;
        map.insert(name, value);
    }
    Ok(map)
}

/// Accept `{"data":[…]}` (OpenAI), `{"models":[…]}` (Ollama) and a bare
/// `["id", …]`. Entries without a string `id` are ignored.
fn parse_models(value: &Value) -> Vec<ModelEntry> {
    let entries = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array());
    let Some(entries) = entries else {
        return Vec::new();
    };
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Value::String(id) if !id.is_empty() => models.push(ModelEntry {
                id: id.clone(),
                context: None,
            }),
            Value::Object(map) => {
                let Some(id) = map.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let context = map
                    .get("context_length")
                    .and_then(Value::as_u64)
                    .or_else(|| map.get("context_window").and_then(Value::as_u64));
                models.push(ModelEntry {
                    id: id.to_owned(),
                    context,
                });
            }
            _ => {}
        }
    }
    models
}

/// Context size for the right-hand column: `1M`, `200K`, `128K`.
fn format_context(context: u64) -> String {
    if context >= 1_000_000 {
        format!("{}M", context / 1_000_000)
    } else if context >= 1_000 {
        format!("{}K", context / 1_000)
    } else {
        context.to_string()
    }
}

/// Spinner glyph for a given tick. Deterministic by construction.
fn spinner(tick: u64) -> &'static str {
    SPINNER[(tick % SPINNER.len() as u64) as usize]
}

/// Read-only viewport of a [`MultiSelect`] (`components::MultiSelect::view`
/// needs `&mut`, but `Wizard::lines` is `&self`). Mirrors its windowing and
/// the `registered` note formatting.
fn fetch_rows(list: &MultiSelect, visible: usize, width: usize) -> Vec<String> {
    let rows = list.visible_rows();
    let len = rows.len();
    if len == 0 || visible == 0 {
        return Vec::new();
    }
    let visible = visible.min(len);
    let mut start = list.top.min(len - visible);
    if list.selected < start {
        start = list.selected;
    }
    if list.selected >= start + visible {
        start = list.selected + 1 - visible;
    }
    let start = start.min(len - visible);
    let mut out = Vec::with_capacity(visible.min(list.len()));
    for (offset, row) in rows[start..(start + visible).min(len)].iter().enumerate() {
        let note = if row.registered {
            if row.note.is_empty() {
                "registered".to_owned()
            } else {
                format!("{} · registered", row.note)
            }
        } else {
            row.note.clone()
        };
        out.push(row_line(
            &RowView {
                marker: start + offset == list.selected,
                checkbox: Some(row.checked),
                label: row.label.clone(),
                note,
            },
            width,
        ));
    }
    out
}

/// The API key the request should use: `api_key_env` wins, otherwise the
/// inline key, otherwise no credential. Mirrors `Llm::new`'s precedence.
fn resolve_key(provider: &Provider) -> Option<String> {
    let from_env = provider
        .api_key_env
        .as_ref()
        .and_then(|name| std::env::var(name).ok())
        .filter(|value| !value.trim().is_empty());
    from_env.or_else(|| {
        provider
            .api_key
            .clone()
            .filter(|value| !value.trim().is_empty())
    })
}

/// Spawn the worker that performs one `GET {base_url}/models` request. The
/// receiver is returned so the caller owns the generation bookkeeping.
fn spawn_models_worker(
    request: FetchRequest,
    generation: u64,
) -> std::io::Result<Receiver<FetchReply>> {
    let (tx, rx) = mpsc::channel::<FetchReply>();
    thread::Builder::new()
        .name("nexi-models".to_owned())
        .spawn(move || {
            let result = request.run();
            // A dropped receiver (cancel, wizard closed) is not an error.
            let _ = tx.send(FetchReply { generation, result });
        })?;
    Ok(rx)
}

/// Retained state of the whole add flow. Survives `push`/`pop`, which is what
/// makes `Esc` restore the previous text and selection.
#[derive(Debug, Default)]
pub(crate) struct ProviderFlow {
    protocol: Select,
    name: TextInput,
    base_url: TextInput,
    auth: Select,
    key: SecretInput,
    env: TextInput,
    models: Select,
    manual: TextInput,
    review: Select,
    confirm: Confirm,
    auth_choice: AuthChoice,
    /// Models entered through the manual page (the `Select` above renders them
    /// after the three actions).
    model_ids: Vec<String>,
    /// `true` once any field was modified: gates the unsaved-changes confirm.
    dirty: bool,
    /// Result list of the last fetch; query/selection scroll are retained.
    fetch_models: MultiSelect,
    fetch_state: FetchState,
    /// Actions of the failure page, in display order.
    fetch_actions: Select,
    fetch_job: Option<FetchJob>,
    /// Bumped on every request and on cancel, so stale replies are ignored.
    fetch_generation: u64,
    /// Custom headers sent with the fetch request (none in the add flow yet,
    /// but the request path supports them for the manage flow).
    headers: BTreeMap<String, String>,
}

impl ProviderFlow {
    /// A fresh flow: default protocol, empty text fields, no models.
    pub(crate) fn new() -> Self {
        let mut flow = Self::default();
        flow.reset();
        flow
    }

    /// Reset every field, keeping the wizard object (used by [`Wizard::new`]).
    fn reset(&mut self) {
        self.protocol = Select::new(
            PROTOCOLS
                .iter()
                .map(|(label, _)| Row::new(*label))
                .collect(),
        );
        self.auth = Select::new(vec![
            Row::new("API key"),
            Row::new("Environment variable"),
            Row::new("None"),
        ]);
        self.review = Select::new(vec![
            Row::new("Save provider"),
            Row::new("Edit configuration"),
            Row::new("Discard"),
        ]);
        self.name = TextInput::new();
        self.base_url = TextInput::new();
        self.key = SecretInput::new();
        self.env = TextInput::new();
        self.manual = TextInput::new();
        self.confirm = Confirm::new();
        self.auth_choice = AuthChoice::Key;
        self.model_ids.clear();
        self.dirty = false;
        self.fetch_models = MultiSelect::new(Vec::new());
        self.fetch_state = FetchState::Loading;
        self.fetch_actions = Select::new(vec![
            Row::new("Retry"),
            Row::new("Edit API key"),
            Row::new("Edit base URL"),
            Row::new("Add manually"),
            Row::new("Skip for now"),
        ]);
        self.fetch_job = None;
        self.fetch_generation = 0;
        self.headers.clear();
        self.rebuild_models();
    }

    /// Rebuild the models page rows: three actions followed by one row per
    /// already collected model id, keeping the cursor on the same index.
    fn rebuild_models(&mut self) {
        let mut rows = vec![
            Row::new("Fetch available models"),
            Row::new("Add manually"),
            Row::new("Skip for now"),
        ];
        rows.extend(self.model_ids.iter().map(|id| Row::new(id.clone())));
        let selected = self.models.selected.min(rows.len() - 1);
        self.models = Select::new(rows);
        self.models.click(selected, VISIBLE);
    }

    /// `true` once any add-flow field was modified.
    pub(crate) fn dirty(&self) -> bool {
        self.dirty
    }

    // -- model fetch ------------------------------------------------------

    /// Resolve the request from the current form values. The provider struct
    /// is built in memory only; nothing is persisted from here.
    fn fetch_request(&self) -> FetchRequest {
        let provider = Provider {
            name: Some(self.name.value().trim().to_owned()),
            api: self.api(),
            base_url: self.base_url.value().trim().to_owned(),
            api_key: match self.auth_choice {
                AuthChoice::Key => {
                    Some(self.key.expose().trim().to_owned()).filter(|key| !key.is_empty())
                }
                _ => None,
            },
            api_key_env: match self.auth_choice {
                AuthChoice::Env => {
                    Some(self.env.value().trim().to_owned()).filter(|name| !name.is_empty())
                }
                _ => None,
            },
            models: Vec::new(),
            headers: self.headers.clone(),
            settings: BTreeMap::new(),
        };
        FetchRequest {
            base_url: provider.base_url.clone(),
            key: resolve_key(&provider),
            headers: provider.headers.clone(),
            timeout: FETCH_TIMEOUT,
        }
    }

    /// Start a fetch from scratch: new generation, fresh worker thread.
    fn start_fetch(&mut self) {
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        let generation = self.fetch_generation;
        self.fetch_state = FetchState::Loading;
        self.fetch_job = None;
        let request = self.fetch_request();
        match spawn_models_worker(request, generation) {
            Ok(rx) => self.fetch_job = Some(FetchJob { generation, rx }),
            Err(error) => {
                self.fetch_state =
                    FetchState::Failed(format!("Unable to start the worker: {error}"));
            }
        }
    }

    /// Whether the model fetch is still running.
    pub(crate) fn busy(&self) -> bool {
        self.fetch_job.is_some()
    }

    /// Abandon the in-flight request: the generation bump makes any late reply
    /// stale, and dropping the receiver makes the worker's send fail quietly.
    fn cancel_fetch(&mut self) {
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        self.fetch_job = None;
        self.fetch_state = FetchState::Loading;
    }

    /// Drain at most one worker reply. Returns `true` when the frame changed.
    pub(crate) fn poll_fetch(&mut self) -> bool {
        let Some(job) = &self.fetch_job else {
            return false;
        };
        match job.rx.try_recv() {
            Ok(reply) => {
                if reply.generation != job.generation {
                    // Stale reply of an abandoned generation: ignore it.
                    return false;
                }
                self.fetch_job = None;
                match reply.result {
                    Ok(models) => self.set_fetch_models(models),
                    Err(error) => self.fetch_state = FetchState::Failed(error),
                }
                true
            }
            Err(TryRecvError::Empty) => {
                // Still running: the spinner advances with the tick counter, so
                // the frame has changed.
                self.fetch_state.is_loading()
            }
            Err(TryRecvError::Disconnected) => {
                self.fetch_job = None;
                if self.fetch_state.is_loading() {
                    self.fetch_state =
                        FetchState::Failed("The fetch worker stopped unexpectedly".to_owned());
                    return true;
                }
                false
            }
        }
    }

    /// Replace the list with a fresh result, marking models that are already
    /// part of this add flow.
    fn set_fetch_models(&mut self, models: Vec<ModelEntry>) {
        let rows = models
            .into_iter()
            .map(|model| {
                // A fresh result starts unselected; membership of the current
                // draft is shown through the `registered` note instead.
                let mut row = MultiRow::new(model.id.clone()).with_checked(false);
                if let Some(context) = model.context {
                    row = row.with_note(format_context(context));
                }
                if self.model_ids.contains(&model.id) {
                    row = row.mark_registered();
                }
                row
            })
            .collect();
        self.fetch_models = MultiSelect::new(rows);
        self.fetch_state = FetchState::Ready;
    }

    /// Protocol selected on the first page.
    fn api(&self) -> Api {
        let (_, spec) = PROTOCOLS[self.protocol.selected.min(PROTOCOLS.len() - 1)];
        Api::from_str(spec).unwrap_or(Api::ChatCompletions)
    }

    /// Push one or more comma/space separated ids, ignoring duplicates.
    fn add_models(&mut self, ids: &[String]) -> bool {
        let before = self.model_ids.len();
        for id in ids {
            if !self.model_ids.contains(id) {
                self.model_ids.push(id.clone());
            }
        }
        let changed = self.model_ids.len() != before;
        if changed {
            self.rebuild_models();
        }
        changed
    }
}

/// Retained state of the `Manage provider` family: search text, provider list
/// cursor, detail settings cursor, the text field of a pending edit and the
/// protocol/model lists. Survives `push`/`pop`, which is what restores the
/// parent selection after `Esc`.
#[derive(Debug, Default)]
pub(crate) struct ManageFlow {
    /// Search input of the provider list.
    query: TextInput,
    /// Filtered provider rows; parallel to `ids`.
    list: Select,
    /// Provider map keys matching `list.rows`, in display order.
    ids: Vec<String>,
    /// Rows of the current provider detail page.
    detail: SettingsList,
    /// Scratch text field of the `Name` / `Base URL` / header pages.
    edit: TextInput,
    /// Scratch secret field of the `Replace API key` page.
    key: SecretInput,
    /// Protocol choices of the detail page, pre-selected from the provider.
    protocol: Select,
    /// Authentication sub-page actions.
    auth: Select,
    /// Custom header rows plus the `+ Add header` action.
    headers: Select,
    /// Two-action delete confirmation (index 0 is `Cancel`).
    confirm: Confirm,
    /// `Delete provider` selection list; parallel to `delete_ids`.
    delete_list: Select,
    /// Provider map keys matching `delete_list.rows`.
    delete_ids: Vec<String>,
    /// Read-only model rows of the `View models` page.
    models: Select,
    /// In-flight `Test connection` request.
    test_job: Option<TestJob>,
    /// Set when the worker could not be spawned; drained by `poll_test`.
    test_error: Option<String>,
    /// Bumped on every test, so stale replies are ignored.
    test_generation: u64,
}

impl ManageFlow {
    /// Rebuild the filtered provider list from `config`, keeping the selected
    /// provider when it survives the new filter and clamping otherwise.
    fn rebuild_list(&mut self, config: &Config) {
        let previous = self.ids.get(self.list.selected).cloned();
        let query = self.query.value().to_lowercase();
        let mut entries: Vec<(&str, &str)> = config
            .providers
            .iter()
            .map(|(id, provider)| (id.as_str(), provider.display(id)))
            .collect();
        entries.sort_by(|left, right| {
            left.1
                .to_lowercase()
                .cmp(&right.1.to_lowercase())
                .then_with(|| left.0.cmp(right.0))
        });
        entries.retain(|(_, display)| display.to_lowercase().contains(&query));

        self.ids = entries.iter().map(|(id, _)| (*id).to_owned()).collect();
        let rows: Vec<Row> = entries
            .iter()
            .map(|(id, display)| {
                let count = config.providers.get(*id).map_or(0, |p| p.models.len());
                Row::new((*display).to_owned()).with_note(format!("{count} models"))
            })
            .collect();
        let selected = previous
            .as_ref()
            .and_then(|id| self.ids.iter().position(|candidate| candidate == id))
            .unwrap_or_else(|| self.list.selected.min(self.ids.len().saturating_sub(1)));
        let len = self.ids.len();
        self.list = Select::new(rows);
        if len > 0 {
            self.list.click(selected.min(len - 1), MANAGE_VISIBLE);
        }
    }

    /// Rebuild the detail rows of `id` and keep the cursor on the same row.
    fn rebuild_detail(&mut self, config: &Config, id: &str) {
        let Some(provider) = config.providers.get(id) else {
            self.detail = SettingsList::new(Vec::new());
            return;
        };
        let previous = self.detail.selected;
        self.detail = SettingsList::new(vec![
            SettingsRow::new("Name", provider.display(id)),
            SettingsRow::new("Protocol", protocol_value(provider.api)),
            SettingsRow::new("Base URL", provider.base_url.clone()),
            SettingsRow::new("Authentication", auth_value(provider)),
            SettingsRow::new("Headers", provider.headers.len().to_string()),
            SettingsRow::new("Models", provider.models.len().to_string()),
            SettingsRow::action("Test connection"),
            SettingsRow::action("Duplicate provider"),
            SettingsRow::action("Delete provider"),
        ]);
        self.detail.click(
            previous.min(self.detail.len().saturating_sub(1)),
            DETAIL_VISIBLE,
        );
    }

    /// Fill the read-only model list of `id`.
    fn rebuild_models(&mut self, config: &Config, id: &str) {
        let default = config
            .default_model
            .split_once('/')
            .and_then(|(provider, model)| (provider == id).then_some(model.to_owned()));
        let rows = config
            .providers
            .get(id)
            .map(|provider| {
                provider
                    .models
                    .iter()
                    .map(|model| {
                        // The model `default_model` points at is the active one.
                        Row::new(model.clone())
                            .with_checked(default.as_deref() == Some(model.as_str()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.models = Select::new(rows);
    }

    /// Rebuild the `Headers` rows of `id`, keeping the cursor on the same
    /// header where possible.
    fn rebuild_headers(&mut self, config: &Config, id: &str) {
        let previous = self.headers.selected;
        let mut rows: Vec<Row> = config
            .providers
            .get(id)
            .map(|provider| {
                provider
                    .headers
                    .iter()
                    .map(|(name, value)| Row::new(name.clone()).with_note(value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        rows.push(Row::new("+ Add header"));
        self.headers = Select::new(rows);
        self.headers.click(
            previous.min(self.headers.len().saturating_sub(1)),
            HEADER_VISIBLE,
        );
    }

    /// Header names of the provider `id`, in the order `headers` renders them.
    fn header_names(config: &Config, id: &str) -> Vec<String> {
        config
            .providers
            .get(id)
            .map(|provider| provider.headers.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Rebuild the `Delete provider` list: same display ordering as `Manage`.
    fn rebuild_delete(&mut self, config: &Config) {
        let mut entries: Vec<(&str, &str)> = config
            .providers
            .iter()
            .map(|(id, provider)| (id.as_str(), provider.display(id)))
            .collect();
        entries.sort_by(|left, right| {
            left.1
                .to_lowercase()
                .cmp(&right.1.to_lowercase())
                .then_with(|| left.0.cmp(right.0))
        });
        self.delete_ids = entries.iter().map(|(id, _)| (*id).to_owned()).collect();
        let rows = entries
            .iter()
            .map(|(id, display)| {
                let count = config.providers.get(*id).map_or(0, |p| p.models.len());
                Row::new((*display).to_owned()).with_note(format!("{count} models"))
            })
            .collect();
        self.delete_list = Select::new(rows);
    }

    /// Whether the `Test connection` worker is still running.
    pub(crate) fn busy(&self) -> bool {
        self.test_job.is_some()
    }

    /// Abandon an in-flight connection test: the generation bump makes any
    /// late reply stale and dropping the receiver makes the worker's send
    /// fail quietly.
    fn cancel_test(&mut self) {
        self.test_generation = self.test_generation.wrapping_add(1);
        self.test_job = None;
    }

    /// Start a connection test for `provider`: a fresh generation and worker.
    /// The caller sets the loading status text.
    fn start_test(&mut self, provider: &Provider) {
        self.test_generation = self.test_generation.wrapping_add(1);
        let generation = self.test_generation;
        self.test_job = None;
        let request = FetchRequest {
            base_url: provider.base_url.clone(),
            key: resolve_key(provider),
            headers: provider.headers.clone(),
            timeout: TEST_TIMEOUT,
        };
        match spawn_models_worker(request, generation) {
            Ok(rx) => self.test_job = Some(TestJob { generation, rx }),
            Err(error) => {
                self.test_job = None;
                self.test_error = Some(format!("Unable to start the worker: {error}"));
            }
        }
    }

    /// Drain the connection test. `Some` carries the new status text when the
    /// state changed; a reply from an abandoned generation is ignored.
    pub(crate) fn poll_test(&mut self) -> Option<String> {
        if let Some(error) = self.test_error.take() {
            return Some(error);
        }
        let job = self.test_job.as_ref()?;
        match job.rx.try_recv() {
            Ok(reply) => {
                if reply.generation != job.generation {
                    return None;
                }
                self.test_job = None;
                Some(match reply.result {
                    Ok(models) => format!("Connected · {} models", models.len()),
                    Err(error) => error,
                })
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.test_job = None;
                Some("The connection test stopped unexpectedly".to_owned())
            }
        }
    }
}

/// Display name of the provider `id`, falling back to the key when the
/// provider disappeared (a save from another page must never panic a frame).
fn detail_name(config: &Config, id: &str) -> String {
    config
        .providers
        .get(id)
        .map(|provider| provider.display(id).to_owned())
        .unwrap_or_else(|| id.to_owned())
}

/// Breadcrumb of a model page: `Providers / {provider} / {model}[ / {tail}]`.
/// The model id is used verbatim (never the display name), so a renamed model
/// keeps the page mapped by the ticket.
fn model_crumb(config: &Config, id: &str, model: &str, tail: &str) -> String {
    let base = format!("Providers / {} / {model}", detail_name(config, id));
    if tail.is_empty() {
        base
    } else {
        format!("{base} / {tail}")
    }
}

/// Short protocol label shown inline on the detail page (matches the sample).
fn protocol_value(api: Api) -> &'static str {
    match api {
        Api::ChatCompletions => "Chat Completions",
        Api::Responses => "Responses API",
    }
}

/// Authentication kind shown inline on the detail page.
fn auth_value(provider: &Provider) -> &'static str {
    if provider
        .api_key_env
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
    {
        "Environment variable"
    } else if provider
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        "API key"
    } else {
        "None"
    }
}

/// Display label of a protocol on the review page.
fn protocol_label(api: Api) -> &'static str {
    match api {
        Api::ChatCompletions => PROTOCOLS[0].0,
        Api::Responses => PROTOCOLS[1].0,
    }
}

/// Split a manual model entry on commas and whitespace.
fn parse_ids(text: &str) -> Vec<String> {
    text.split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Model pages render every row; the shared `window()` clamps the frame to the
/// terminal height and scrolls to the focused row.
fn render_all(len: usize) -> usize {
    len.max(1)
}

/// Rows of a settings list with an optional inline editor on one row.
fn settings_lines(
    list: &SettingsList,
    visible: usize,
    width: usize,
    inline: Option<(usize, String)>,
) -> Vec<String> {
    let start = list.scroll_top();
    list.view(visible)
        .into_iter()
        .enumerate()
        .map(|(offset, mut view)| {
            if let Some((row, text)) = &inline
                && start + offset == *row
            {
                view.note = text.clone();
            }
            row_line(&view, width)
        })
        .collect()
}

/// One list row whose value column may be muted (an unsupported mapping).
///
/// The row is assembled from display widths, never by splitting the rendered
/// line: at a narrow terminal the note is truncated or dropped and the head is
/// fitted into what is left, so no width (1 cell and up), note length or
/// multi-byte content can panic or overflow the requested width.
fn row_line_note(view: &RowView, width: usize, muted: bool) -> String {
    if !muted || view.note.is_empty() || width <= 2 {
        return row_line(view, width);
    }
    let inner = width - 2;
    // Keep one cell for the gap between the label and the note.
    let note = fit(&view.note, inner.saturating_sub(1));
    let note_width = width_of(&note);
    let mut head_view = view.clone();
    head_view.note.clear();
    let head = head_view
        .line(inner.saturating_sub(note_width))
        .trim_end()
        .to_owned();
    let gap = inner.saturating_sub(width_of(&head) + note_width);
    format!(
        "  {head}{}{}{note}{}",
        " ".repeat(gap),
        super::MUTED,
        super::RESET
    )
}

/// Shared navigation of a [`SettingsList`] page.
fn settings_nav(list: &mut SettingsList, key: Key, visible: usize) -> bool {
    match key {
        Key::Up | Key::MouseWheelUp => list.up(visible),
        Key::Down | Key::MouseWheelDown => list.down(visible),
        Key::PageUp => list.page(-1, visible),
        Key::PageDown => list.page(1, visible),
        Key::Home => list.home(),
        Key::End => list.end(),
        _ => return false,
    }
    true
}

/// Shared navigation of a [`Select`] page.
fn select_nav(list: &mut Select, key: Key, visible: usize) -> bool {
    match key {
        Key::Up | Key::MouseWheelUp => list.up(visible),
        Key::Down | Key::MouseWheelDown => list.down(visible),
        Key::PageUp => list.page(-1, visible),
        Key::PageDown => list.page(1, visible),
        Key::Home => list.home(),
        Key::End => list.end(),
        _ => return false,
    }
    true
}

/// Index of the list row a click landed on for a page whose first body row is
/// terminal row `top` (1-based) and has no blank separators.
fn simple_click(top: usize, row: usize, len: usize) -> Option<usize> {
    row.checked_sub(top).filter(|index| *index < len)
}

/// Model detail click mapping: title + blank precede the rows, and a blank line
/// separates the value rows from the commands.
fn detail_click(row: usize, start: usize, len: usize) -> Option<usize> {
    let body = row.checked_sub(3)?;
    let blank = MODEL_DETAIL_ACTION.saturating_sub(start);
    let index = if MODEL_DETAIL_ACTION < start {
        start + body
    } else if body == blank {
        return None;
    } else if body < blank {
        start + body
    } else {
        start + body - 1
    };
    (index < len).then_some(index)
}

/// One list row drawn with the shared margin + accent marker treatment.
fn list_lines(select: &Select, visible: usize, width: usize) -> Vec<String> {
    select
        .view(visible)
        .iter()
        .map(|view| row_line(view, width))
        .collect()
}

/// Text of `input` with a block cursor at the caret.
fn muted_line(text: &str, width: usize) -> String {
    super::muted(text, width)
}

fn caret(value: &str, cursor: usize) -> String {
    let cursor = cursor.min(value.len());
    let mut out = String::with_capacity(value.len() + 1);
    out.push_str(&value[..cursor]);
    out.push('█');
    out.push_str(&value[cursor..]);
    out
}

/// The plaintext of a [`SecretInput`] is never rendered: only `•` glyphs and
/// the caret position.
fn secret_caret(secret: &SecretInput) -> String {
    let masked: Vec<char> = secret.masked().chars().collect();
    let index = secret.masked_cursor().min(masked.len());
    let mut out: String = masked[..index].iter().collect();
    out.push('█');
    out.extend(masked[index..].iter());
    out
}

/// One read-only info row of the authentication sub-page: label on the left,
/// value right-aligned against the full width.
fn info_row(label: &str, value: &str, width: usize) -> String {
    let inner = width.saturating_sub(4);
    fit(&format!("    {}", pad(label, value, inner)), width)
}

/// Right-aligned header value, truncated with `…` when the name leaves no
/// room. `width_of` keeps the marker/margin/space out of the value budget.
fn header_note(name: &str, value: &str, width: usize) -> String {
    let room = width.saturating_sub(width_of(name) + 3);
    fit(value, room)
}

/// Seed an edit field with `value`. The field is shared between the name and
/// value pages, so an unconditional replace keeps no stale state behind.
fn seed(input: &mut TextInput, value: &str) {
    input.clear();
    input.insert_str(value);
}

/// Same contract as [`seed`], for the masked secret field.
fn seed_secret(secret: &mut SecretInput, value: &str) {
    secret.clear();
    secret.insert_str(value);
}

fn input_view(label: String) -> RowView {
    RowView {
        marker: true,
        checkbox: None,
        label,
        note: String::new(),
    }
}

fn plain_view(label: String) -> RowView {
    RowView {
        marker: false,
        checkbox: None,
        label,
        note: String::new(),
    }
}

/// Text-editing key handling shared by every input page.
///
/// `Some(true)` means the value changed (so the flow is dirty), `Some(false)`
/// means only the caret moved, `None` means "not a text key".
fn text_edit(input: &mut TextInput, key: Key) -> Option<bool> {
    match key {
        Key::Char(character) => {
            input.insert(character);
            Some(true)
        }
        Key::Space => {
            input.insert(' ');
            Some(true)
        }
        Key::Backspace => {
            input.backspace();
            Some(true)
        }
        Key::Delete => {
            input.delete();
            Some(true)
        }
        Key::Left => {
            input.left();
            Some(false)
        }
        Key::Right => {
            input.right();
            Some(false)
        }
        Key::Home => {
            input.home();
            Some(false)
        }
        Key::End => {
            input.end();
            Some(false)
        }
        _ => None,
    }
}

/// Same contract as [`text_edit`], for the masked secret field.
fn secret_edit(secret: &mut SecretInput, key: Key) -> Option<bool> {
    match key {
        Key::Char(character) => {
            secret.insert(character);
            Some(true)
        }
        Key::Space => {
            secret.insert(' ');
            Some(true)
        }
        Key::Backspace => {
            secret.backspace();
            Some(true)
        }
        Key::Delete => {
            secret.delete();
            Some(true)
        }
        Key::Left => {
            secret.left();
            Some(false)
        }
        Key::Right => {
            secret.right();
            Some(false)
        }
        Key::Home => {
            secret.home();
            Some(false)
        }
        Key::End => {
            secret.end();
            Some(false)
        }
        _ => None,
    }
}

impl Wizard {
    /// Body rows of the current provider page. `None` pages never get here.
    pub(crate) fn add_body(&self, width: usize) -> Vec<String> {
        match self.current() {
            Page::Manage => self.manage_body(width),
            Page::Detail(_) => self.detail_body(width),
            Page::DetailName(_) => vec![row_line(
                &input_view(caret(self.manage.edit.value(), self.manage.edit.cursor)),
                width,
            )],
            Page::DetailProtocol(_) => list_lines(&self.manage.protocol, PROTOCOLS.len(), width),
            Page::DetailBaseUrl(_) => vec![row_line(
                &input_view(caret(self.manage.edit.value(), self.manage.edit.cursor)),
                width,
            )],
            Page::DetailAuth(_) => self.auth_body(width),
            Page::DetailApiKey(_) => {
                vec![row_line(&input_view(secret_caret(&self.manage.key)), width)]
            }
            Page::DetailEnvVar(_) => vec![row_line(
                &input_view(caret(self.manage.edit.value(), self.manage.edit.cursor)),
                width,
            )],
            Page::DetailHeaders(_) => self.headers_body(width),
            Page::DetailHeaderName { .. } | Page::DetailHeaderValue { .. } => vec![row_line(
                &input_view(caret(self.manage.edit.value(), self.manage.edit.cursor)),
                width,
            )],
            Page::DeletePick => {
                if self.manage.delete_ids.is_empty() {
                    vec![muted_line("  No providers configured", width)]
                } else {
                    list_lines(&self.manage.delete_list, VISIBLE, width)
                }
            }
            Page::DeleteConfirm { .. } => self.delete_body(width),
            Page::Models(_) => self.models_body(width),
            Page::ModelDetail { .. }
            | Page::ModelLimits { .. }
            | Page::ModelThinking { .. }
            | Page::ModelEfforts { .. }
            | Page::ModelMapping { .. }
            | Page::ModelModalities { .. }
            | Page::ModelCapabilities { .. }
            | Page::ModelPricing { .. }
            | Page::ModelAdvanced { .. }
            | Page::ModelHeaders { .. }
            | Page::ModelParams { .. }
            | Page::ModelCompatibility { .. }
            | Page::ModelDelete { .. } => self.model_body(width),
            Page::AddProtocol => list_lines(&self.add.protocol, PROTOCOLS.len(), width),
            Page::AddName => vec![row_line(
                &input_view(caret(self.add.name.value(), self.add.name.cursor)),
                width,
            )],
            Page::AddBaseUrl => vec![row_line(
                &input_view(caret(self.add.base_url.value(), self.add.base_url.cursor)),
                width,
            )],
            Page::AddAuth => list_lines(&self.add.auth, 3, width),
            Page::AddKey => vec![row_line(&input_view(secret_caret(&self.add.key)), width)],
            Page::AddEnvVar => vec![row_line(
                &input_view(caret(self.add.env.value(), self.add.env.cursor)),
                width,
            )],
            Page::AddModels => list_lines(&self.add.models, VISIBLE, width),
            Page::AddModelsManual => {
                let mut body = vec![row_line(
                    &input_view(caret(self.add.manual.value(), self.add.manual.cursor)),
                    width,
                )];
                if !self.add.model_ids.is_empty() {
                    body.push(String::new());
                    body.extend(
                        self.add
                            .model_ids
                            .iter()
                            .map(|id| row_line(&plain_view(id.clone()), width)),
                    );
                }
                body
            }
            Page::AddReview => self.review_body(width),
            Page::AddFetch => self.fetch_body(width),
            Page::UnsavedChanges => {
                let rows = [Row::new("Cancel"), Row::new("Discard")];
                rows.iter()
                    .enumerate()
                    .map(|(index, row)| {
                        row_line(
                            &RowView {
                                marker: index == self.add.confirm.selected,
                                checkbox: None,
                                label: row.label.clone(),
                                note: String::new(),
                            },
                            width,
                        )
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Search row + filtered provider rows; a muted note when nothing matches.
    fn manage_body(&self, width: usize) -> Vec<String> {
        let query = self.manage.query.value();
        let label = if query.is_empty() {
            "Search providers…".to_owned()
        } else {
            caret(query, self.manage.query.cursor)
        };
        let mut body = vec![row_line(&input_view(label), width)];
        body.push(String::new());
        if self.manage.ids.is_empty() {
            body.push(muted_line("  No providers match", width));
            return body;
        }
        body.extend(list_lines(&self.manage.list, MANAGE_VISIBLE, width));
        body
    }

    /// Settings rows plus the command rows, with a blank line before the
    /// commands (as in the sample frame).
    fn detail_body(&self, width: usize) -> Vec<String> {
        let start = self.manage.detail.scroll_top();
        let mut body = Vec::with_capacity(DETAIL_VISIBLE + 1);
        for (offset, view) in self
            .manage
            .detail
            .view(DETAIL_VISIBLE)
            .into_iter()
            .enumerate()
        {
            if start + offset == DETAIL_FIRST_ACTION {
                body.push(String::new());
            }
            body.push(row_line(&view, width));
        }
        body
    }

    /// Configured model ids; `Enter` opens the model detail page.
    fn models_body(&self, width: usize) -> Vec<String> {
        if self.manage.models.is_empty() {
            return vec![muted_line("  No models configured", width)];
        }
        list_lines(&self.manage.models, MODEL_VISIBLE, width)
    }

    /// Authentication sub-page: the current kind, the masked key when one is
    /// set, then the replace / use-env / remove actions.
    fn auth_body(&self, width: usize) -> Vec<String> {
        let kind = match self.current() {
            Page::DetailAuth(id) => self.config.providers.get(id).map(auth_value),
            _ => None,
        };
        let kind = kind.unwrap_or("None");
        let mut body = vec![info_row("Type", kind, width)];
        if kind == "API key" {
            body.push(info_row("API key", BULLETS, width));
        }
        body.push(String::new());
        body.extend(list_lines(&self.manage.auth, 3, width));
        body
    }

    /// Header rows (name left, value right-aligned) plus `+ Add header`.
    fn headers_body(&self, width: usize) -> Vec<String> {
        // The last row is the add action, not a header.
        let headers = self.manage.headers.len().saturating_sub(1);
        let start = self.manage.headers.scroll_top();
        let mut body = Vec::new();
        for (offset, mut view) in self
            .manage
            .headers
            .view(HEADER_VISIBLE)
            .into_iter()
            .enumerate()
        {
            let index = start + offset;
            // A blank line separates the headers from the add action.
            if index == headers && headers > 0 {
                body.push(String::new());
            }
            if index < headers {
                view.note = header_note(&view.label, &view.note, width);
            }
            body.push(row_line(&view, width));
        }
        body
    }

    /// Delete confirmation: the provider, the model count it takes with it and
    /// the two actions (default = `Cancel`).
    fn delete_body(&self, width: usize) -> Vec<String> {
        let Page::DeleteConfirm { id } = self.current() else {
            return Vec::new();
        };
        let Some(provider) = self.config.providers.get(id) else {
            return vec![muted_line("  This provider no longer exists", width)];
        };
        let mut body = vec![
            fit(&format!("  {}", provider.display(id)), width),
            fit(
                &format!("  {} models will also be removed.", provider.models.len()),
                width,
            ),
            String::new(),
        ];
        for (index, label) in ["Cancel", "Delete provider"].iter().enumerate() {
            body.push(row_line(
                &RowView {
                    marker: index == self.manage.confirm.selected(),
                    checkbox: None,
                    label: (*label).to_owned(),
                    note: String::new(),
                },
                width,
            ));
        }
        body
    }

    fn review_body(&self, width: usize) -> Vec<String> {
        let inner = width.saturating_sub(2);
        let name = self.add.name.value().trim();
        let name = if name.is_empty() { "Untitled" } else { name };
        let base_url = self.add.base_url.value().trim();
        let base_url = if base_url.is_empty() { "…" } else { base_url };
        let (auth_label, auth_note) = match self.add.auth_choice {
            AuthChoice::Key => (
                "API key",
                if self.add.key.is_empty() {
                    "Not set".to_owned()
                } else {
                    "Configured".to_owned()
                },
            ),
            AuthChoice::Env => (
                "Environment variable",
                match self.add.env.value().trim() {
                    "" => "Not set".to_owned(),
                    value => value.to_owned(),
                },
            ),
            AuthChoice::None => ("Authentication", "None".to_owned()),
        };
        let mut body = vec![
            fit(&format!("  {name}"), width),
            fit(&format!("  {}", protocol_label(self.add.api())), width),
            fit(&format!("  {base_url}"), width),
            fit(&format!("  {}", pad(auth_label, &auth_note, inner)), width),
            fit(
                &format!(
                    "  {}",
                    pad("Models", &self.add.model_ids.len().to_string(), inner)
                ),
                width,
            ),
            String::new(),
        ];
        body.extend(list_lines(&self.add.review, 3, width));
        body
    }

    /// Body of the current model page.
    fn model_body(&self, width: usize) -> Vec<String> {
        if let Some(choice) = self.model.choice {
            return choice
                .options()
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    row_line(
                        &RowView {
                            marker: index == self.model.chosen,
                            checkbox: None,
                            label: (*label).to_owned(),
                            note: String::new(),
                        },
                        width,
                    )
                })
                .collect();
        }
        match self.current() {
            Page::ModelDetail { .. } => {
                let start = self.model.detail.scroll_top();
                let inline = self.inline(self.model.detail.selected);
                let mut body = Vec::new();
                for (offset, mut view) in self
                    .model
                    .detail
                    .view(render_all(self.model.detail.len()))
                    .into_iter()
                    .enumerate()
                {
                    let index = start + offset;
                    if index == MODEL_DETAIL_ACTION {
                        body.push(String::new());
                    }
                    if let Some((row, text)) = &inline
                        && index == *row
                    {
                        view.note = text.clone();
                    }
                    body.push(row_line(&view, width));
                }
                body
            }
            Page::ModelLimits { .. } => settings_lines(
                &self.model.limits,
                render_all(self.model.limits.len()),
                width,
                self.inline(self.model.limits.selected),
            ),
            Page::ModelThinking { .. } => settings_lines(
                &self.model.thinking,
                render_all(self.model.thinking.len()),
                width,
                self.inline(self.model.thinking.selected),
            ),
            Page::ModelEfforts { .. } => fetch_rows(&self.model.efforts, EFFORT_VISIBLE, width),
            Page::ModelMapping { .. } => self.mapping_body(width),
            Page::ModelModalities { .. } => self.modality_body(width),
            Page::ModelCapabilities { .. } => settings_lines(
                &self.model.capabilities,
                render_all(self.model.capabilities.len()),
                width,
                None,
            ),
            Page::ModelPricing { .. } => settings_lines(
                &self.model.pricing,
                render_all(self.model.pricing.len()),
                width,
                self.inline(self.model.pricing.selected),
            ),
            Page::ModelAdvanced { .. } => settings_lines(
                &self.model.advanced,
                render_all(self.model.advanced.len()),
                width,
                self.inline(self.model.advanced.selected),
            ),
            Page::ModelHeaders { .. } => self.key_rows_body(&self.model.headers, width),
            Page::ModelParams { .. } => self.key_rows_body(&self.model.params, width),
            Page::ModelCompatibility { .. } => settings_lines(
                &self.model.compatibility,
                render_all(self.model.compatibility.len()),
                width,
                None,
            ),
            Page::ModelDelete { .. } => self.delete_model_body(width),
            _ => Vec::new(),
        }
    }

    /// Effort mapping: the `Unsupported` value column is muted.
    fn mapping_body(&self, width: usize) -> Vec<String> {
        let Some((id, model)) = self.model_key() else {
            return Vec::new();
        };
        let thinking = self
            .model_settings_of(&id, &model)
            .thinking
            .unwrap_or_default();
        let efforts = supported_efforts(&thinking);
        let start = self.model.mapping.scroll_top();
        let inline = self.inline(self.model.mapping.selected);
        self.model
            .mapping
            .view(render_all(self.model.mapping.len()))
            .into_iter()
            .enumerate()
            .map(|(offset, mut view)| {
                if let Some((row, text)) = &inline
                    && start + offset == *row
                {
                    view.note = text.clone();
                    return row_line(&view, width);
                }
                let muted = efforts
                    .get(start + offset)
                    .is_some_and(|effort| effort_value_is_unsupported(&thinking, *effort));
                row_line_note(&view, width, muted)
            })
            .collect()
    }

    /// Two labelled sections of checkboxes in one page.
    fn modality_body(&self, width: usize) -> Vec<String> {
        let mut body = vec![muted_line("  Input", width)];
        for (index, modality) in INPUT_MODALITIES.iter().enumerate() {
            body.push(self.modality_row(index, *modality, width));
        }
        body.push(String::new());
        body.push(muted_line("  Output", width));
        for (offset, modality) in OUTPUT_MODALITIES.iter().enumerate() {
            body.push(self.modality_row(MODALITY_OUTPUT + offset, *modality, width));
        }
        body
    }

    fn modality_row(&self, index: usize, modality: Modality, width: usize) -> String {
        row_line(
            &RowView {
                marker: index == self.model.modalities.selected,
                checkbox: Some(self.model.modalities.checked[index]),
                label: modality_label(modality).to_owned(),
                note: String::new(),
            },
            width,
        )
    }

    /// Header/parameter rows plus the add action, with the inline editor.
    fn key_rows_body(&self, rows: &Select, width: usize) -> Vec<String> {
        let start = rows.scroll_top();
        let last = rows.len().saturating_sub(1);
        let mut body = Vec::new();
        for (offset, mut view) in rows.view(render_all(rows.len())).into_iter().enumerate() {
            let index = start + offset;
            if index == last && last > 0 {
                body.push(String::new());
            }
            if self.model.editing && index == rows.selected {
                let text = caret(self.model.edit.value(), self.model.edit.cursor);
                if index == last {
                    match &self.model.pending {
                        Some(name) => {
                            view.label = name.clone();
                            view.note = text;
                        }
                        None => {
                            view.label = text;
                            view.note.clear();
                        }
                    }
                } else {
                    view.note = text;
                }
            }
            body.push(row_line(&view, width));
        }
        body
    }

    /// `Delete model` confirmation; `Cancel` is the default.
    fn delete_model_body(&self, width: usize) -> Vec<String> {
        let Some((id, model)) = self.model_key() else {
            return Vec::new();
        };
        let mut body = vec![
            fit(&format!("  {model}"), width),
            muted_line(
                &format!(
                    "  Removes this model from {}.",
                    detail_name(&self.config, &id)
                ),
                width,
            ),
            String::new(),
        ];
        for (index, label) in ["Cancel", "Delete model"].iter().enumerate() {
            body.push(row_line(
                &RowView {
                    marker: index == self.model.confirm.selected(),
                    checkbox: None,
                    label: (*label).to_owned(),
                    note: String::new(),
                },
                width,
            ));
        }
        body
    }

    /// Body of the model-fetch page: spinner while loading, searchable
    /// multi-select on success, title + error + actions on failure.
    fn fetch_body(&self, width: usize) -> Vec<String> {
        if self.add.fetch_state.is_loading() {
            return vec![fit(
                &format!("  {} Fetching available models…", spinner(self.tick)),
                width,
            )];
        }
        if let Some(error) = self.add.fetch_state.error() {
            let mut body = vec![
                fit("  Unable to fetch models", width),
                muted_line(&format!("  {error}"), width),
                String::new(),
            ];
            body.extend(list_lines(&self.add.fetch_actions, 5, width));
            return body;
        }
        let query = self.add.fetch_models.query();
        let label = if query.is_empty() {
            "Search models…".to_owned()
        } else {
            caret(query, query.len())
        };
        let mut body = vec![row_line(&input_view(label), width)];
        if self.add.fetch_models.is_empty() {
            body.push(muted_line("  No models available", width));
        } else {
            body.extend(fetch_rows(&self.add.fetch_models, VISIBLE, width));
        }
        body.push(String::new());
        body.push(muted_line(
            &format!("  {}", self.add.fetch_models.footer()),
            width,
        ));
        body
    }

    /// Route one key press for every provider page (the root and the `Todo`
    /// stubs are handled by `mod.rs`).
    pub(crate) fn handle_add(&mut self, key: Key) -> bool {
        match self.current() {
            Page::AddProtocol => self.handle_protocol(key),
            Page::AddName => self.handle_name(key),
            Page::AddBaseUrl => self.handle_base_url(key),
            Page::AddAuth => self.handle_auth(key),
            Page::AddKey => self.handle_key_page(key),
            Page::AddEnvVar => self.handle_env_page(key),
            Page::AddModels => self.handle_models(key),
            Page::AddModelsManual => self.handle_manual(key),
            Page::AddReview => self.handle_review(key),
            Page::AddFetch => self.handle_fetch(key),
            Page::UnsavedChanges => self.handle_unsaved(key),
            _ => true,
        }
    }

    // -- manage pages -----------------------------------------------------

    /// Rebuild the manage list from the current config (called by `mod.rs`
    /// right before pushing `Page::Manage`).
    pub(crate) fn rebuild_manage(&mut self) {
        self.manage.rebuild_list(&self.config);
    }

    /// The `(provider, model)` the current model page points at.
    fn model_key(&self) -> Option<(String, String)> {
        match self.current() {
            Page::ModelDetail { id, model }
            | Page::ModelLimits { id, model }
            | Page::ModelThinking { id, model }
            | Page::ModelEfforts { id, model }
            | Page::ModelMapping { id, model }
            | Page::ModelModalities { id, model }
            | Page::ModelCapabilities { id, model }
            | Page::ModelPricing { id, model }
            | Page::ModelAdvanced { id, model }
            | Page::ModelHeaders { id, model }
            | Page::ModelParams { id, model }
            | Page::ModelCompatibility { id, model }
            | Page::ModelDelete { id, model } => Some((id.clone(), model.clone())),
            _ => None,
        }
    }

    /// Settings of `model`, cloned so a rejected edit cannot mutate the live
    /// configuration.
    fn model_settings_of(&self, id: &str, model: &str) -> ModelSettings {
        self.config
            .model_settings(id, model)
            .cloned()
            .unwrap_or_default()
    }

    /// Rebuild every model list of the current page from the live config.
    fn rebuild_model_pages(&mut self) {
        if let Some((id, model)) = self.model_key() {
            self.model.rebuild(&self.config, &id, &model);
        }
    }

    /// The single write path of the wizard: validate the candidate, then save it
    /// atomically and publish it to the host. Nothing reaches the disk when
    /// validation fails; the status line carries the English error.
    fn commit_config(&mut self, next: Config, message: &str) -> bool {
        if let Err(error) = next.validate() {
            self.set_status(Some(error.to_string()));
            return false;
        }
        match next.save(&self.path) {
            Ok(()) => {
                self.set_status((!message.is_empty()).then(|| message.to_owned()));
                self.apply_saved(next);
                true
            }
            Err(error) => {
                self.set_status(Some(format!("Unable to save configuration: {error}")));
                false
            }
        }
    }

    /// Apply `edit` to a copy of the settings of `model`, then validate and save.
    fn edit_settings<F>(&mut self, id: &str, model: &str, message: &str, edit: F)
    where
        F: FnOnce(&mut ModelSettings),
    {
        let mut next = self.config.clone();
        edit(next.model_settings_mut(id, model));
        if self.commit_config(next, message) {
            self.rebuild_model_pages();
        }
    }

    /// Open the inline text editor seeded with `text`.
    fn start_edit(&mut self, text: String) {
        self.model.edit.set(text);
        self.model.editing = true;
        self.set_status(None);
    }

    /// Row index and caret text of the open inline editor, for the renderer.
    fn inline(&self, selected: usize) -> Option<(usize, String)> {
        self.model.editing.then(|| {
            (
                selected,
                caret(self.model.edit.value(), self.model.edit.cursor),
            )
        })
    }

    /// Open a model sub-page and fill its lists from the live config.
    fn open_model_page(&mut self, page: Page) {
        self.set_status(None);
        self.push(page);
        self.rebuild_model_pages();
    }

    /// Open an inline choice list with the cursor on `chosen`.
    fn open_choice(&mut self, choice: Choice, chosen: usize) {
        self.model.choice = Some(choice);
        self.model.chosen = chosen.min(choice.options().len().saturating_sub(1));
        self.set_status(None);
    }

    /// Route one key press for the `Manage provider` pages.
    pub(crate) fn handle_manage(&mut self, key: Key) -> bool {
        let page = self.current().clone();
        match page {
            Page::Manage => self.handle_manage_list(key),
            Page::Detail(id) => self.handle_detail(key, &id),
            Page::DetailName(id) => self.handle_detail_name(key, &id),
            Page::DetailProtocol(id) => self.handle_detail_protocol(key, &id),
            Page::DetailBaseUrl(id) => self.handle_detail_base_url(key, &id),
            Page::DetailAuth(id) => self.handle_detail_auth(key, &id),
            Page::DetailApiKey(id) => self.handle_detail_api_key(key, &id),
            Page::DetailEnvVar(id) => self.handle_detail_env_var(key, &id),
            Page::DetailHeaders(id) => self.handle_detail_headers(key, &id),
            Page::DetailHeaderName { id, index } => self.handle_detail_header_name(key, &id, index),
            Page::DetailHeaderValue { id, name } => {
                self.handle_detail_header_value(key, &id, &name)
            }
            Page::Models(_) => self.handle_models_page(key),
            _ => true,
        }
    }

    /// Route one key press for the model detail family.
    pub(crate) fn handle_model(&mut self, key: Key) -> bool {
        let page = self.current().clone();
        let Some((id, model)) = self.model_key() else {
            return true;
        };
        if let Some(choice) = self.model.choice {
            return self.handle_model_choice(key, choice, &id, &model);
        }
        if self.model.editing {
            return self.handle_model_edit(key, &id, &model);
        }
        match page {
            Page::ModelDetail { .. } => self.handle_model_detail(key, &id, &model),
            Page::ModelLimits { .. } => self.handle_model_limits(key, &id, &model),
            Page::ModelThinking { .. } => self.handle_model_thinking(key, &id, &model),
            Page::ModelEfforts { .. } => self.handle_model_efforts(key, &id, &model),
            Page::ModelMapping { .. } => self.handle_model_mapping(key, &id, &model),
            Page::ModelModalities { .. } => self.handle_model_modalities(key, &id, &model),
            Page::ModelCapabilities { .. } => self.handle_model_capabilities(key, &id, &model),
            Page::ModelPricing { .. } => self.handle_model_pricing(key, &id, &model),
            Page::ModelAdvanced { .. } => self.handle_model_advanced(key, &id, &model),
            Page::ModelHeaders { .. } => self.handle_model_keys(key, KeyRows::Headers, &id, &model),
            Page::ModelParams { .. } => self.handle_model_keys(key, KeyRows::Params, &id, &model),
            Page::ModelCompatibility { .. } => self.handle_model_compatibility(key, &id, &model),
            Page::ModelDelete { .. } => self.handle_model_delete(key, &id, &model),
            _ => true,
        };
        true
    }

    fn handle_model_detail(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.detail, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let Some(row) = self
                    .model
                    .detail
                    .selected_row()
                    .map(|row| row.label.clone())
                else {
                    return true;
                };
                self.open_model_row(&row, id, model);
            }
            Key::Click { row, .. } => {
                let start = self.model.detail.scroll_top();
                let len = self.model.detail.len();
                if let Some(index) = detail_click(row, start, len) {
                    self.model.detail.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// `Enter` on a detail row: open the editor, the group page or the action.
    fn open_model_row(&mut self, row: &str, id: &str, model: &str) {
        let settings = self.model_settings_of(id, model);
        match row {
            "Display name" => self.start_edit(settings.display_name.unwrap_or_default()),
            "Model ID" => self.set_status(Some("The model id is fixed".to_owned())),
            "API protocol" => {
                let chosen = match settings.api {
                    None => 0,
                    Some(Api::ChatCompletions) => 1,
                    Some(Api::Responses) => 2,
                };
                self.open_choice(Choice::Protocol, chosen);
            }
            "Enabled" => {
                let next = if settings.enabled == Some(false) {
                    Some(true)
                } else {
                    Some(false)
                };
                let message = if next == Some(true) {
                    "Model enabled"
                } else {
                    "Model disabled"
                };
                self.edit_settings(id, model, message, |settings| settings.enabled = next);
            }
            "Description" => self.start_edit(settings.description.unwrap_or_default()),
            "Token limits" => self.open_model_page(Page::ModelLimits {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Thinking" => self.open_model_page(Page::ModelThinking {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Modalities" => self.open_model_page(Page::ModelModalities {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Capabilities" => self.open_model_page(Page::ModelCapabilities {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Pricing" => self.open_model_page(Page::ModelPricing {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Advanced" => self.open_model_page(Page::ModelAdvanced {
                id: id.to_owned(),
                model: model.to_owned(),
            }),
            "Set as default" => {
                let mut next = self.config.clone();
                next.set_default_model(id, model);
                self.commit_config(next, "Default model set");
            }
            "Duplicate model" => self.duplicate_model(id, model),
            "Delete model" => {
                self.model.confirm = Confirm::new();
                self.open_model_page(Page::ModelDelete {
                    id: id.to_owned(),
                    model: model.to_owned(),
                });
            }
            _ => {}
        }
    }

    /// Copy the settings of `model` under the next free `-copy` id.
    fn duplicate_model(&mut self, id: &str, model: &str) {
        let mut next = self.config.clone();
        let Some(models) = next
            .providers
            .get(id)
            .map(|provider| provider.models.clone())
        else {
            return;
        };
        let copy_id = unique_model_id(&models, model);
        let Some(provider) = next.providers.get_mut(id) else {
            return;
        };
        provider.models.push(copy_id.clone());
        if let Some(settings) = provider.settings.get(model).cloned() {
            provider.settings.insert(copy_id.clone(), settings);
        }
        if self.commit_config(next, &format!("Duplicated as {copy_id}")) {
            self.manage.rebuild_models(&self.config, id);
            self.rebuild_model_pages();
        }
    }

    fn handle_model_limits(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.limits, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let settings = self.model_settings_of(id, model);
                let seed = match self.model.limits.selected {
                    0 => settings.context_window,
                    1 => settings.max_input_tokens,
                    2 => settings.max_output_tokens,
                    _ => settings.default_output_tokens,
                };
                self.start_edit(seed.map(|value| value.to_string()).unwrap_or_default());
            }
            Key::Click { row, .. } => {
                let len = self.model.limits.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.limits.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_thinking(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.thinking, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let settings = self.model_settings_of(id, model);
                let thinking = settings.thinking.clone().unwrap_or_default();
                match self.model.thinking.selected {
                    0 => {
                        let next = cycle_tristate(thinking.support);
                        self.edit_settings(id, model, "Thinking support saved", |settings| {
                            settings
                                .thinking
                                .get_or_insert_with(Thinking::default)
                                .support = next;
                        });
                    }
                    1 => {
                        let chosen = match thinking.default_effort {
                            None => 0,
                            Some(effort) => effort.ordinal() as usize + 1,
                        };
                        self.open_choice(Choice::DefaultEffort, chosen);
                    }
                    2 => self.open_model_page(Page::ModelEfforts {
                        id: id.to_owned(),
                        model: model.to_owned(),
                    }),
                    3 => self.open_model_page(Page::ModelMapping {
                        id: id.to_owned(),
                        model: model.to_owned(),
                    }),
                    4 => {
                        let chosen = match &thinking.format {
                            None | Some(RequestFormat::Auto) => 0,
                            Some(RequestFormat::ReasoningEffort) => 1,
                            Some(RequestFormat::ReasoningEffortNested) => 2,
                            Some(RequestFormat::ThinkingBudget) => 3,
                            Some(RequestFormat::Custom(_)) => 4,
                        };
                        self.open_choice(Choice::RequestFormat, chosen);
                    }
                    _ => {
                        let seed = match thinking.budget {
                            Some(Budget::Fixed(tokens)) => tokens.get().to_string(),
                            _ => String::new(),
                        };
                        self.start_edit(seed);
                    }
                }
            }
            Key::Click { row, .. } => {
                let len = self.model.thinking.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.thinking.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_efforts(&mut self, key: Key, id: &str, model: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.model.efforts.up(),
            Key::Down | Key::MouseWheelDown => self.model.efforts.down(),
            Key::PageUp => self.model.efforts.page(-1, EFFORT_VISIBLE),
            Key::PageDown => self.model.efforts.page(1, EFFORT_VISIBLE),
            Key::Home => self.model.efforts.home(),
            Key::End => self.model.efforts.end(),
            Key::Space => self.model.efforts.toggle(),
            // `Tab` toggles and advances, like a checklist.
            // `Tab` moves to the next row and toggles it, like a checklist.
            Key::Tab => {
                self.model.efforts.down();
                self.model.efforts.toggle();
            }
            Key::Enter => {
                let efforts: Vec<Effort> = Effort::ALL
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| {
                        self.model
                            .efforts
                            .rows
                            .get(*index)
                            .is_some_and(|row| row.checked)
                    })
                    .map(|(_, effort)| *effort)
                    .collect();
                self.edit_settings(id, model, "Supported efforts saved", |settings| {
                    settings
                        .thinking
                        .get_or_insert_with(Thinking::default)
                        .efforts = Some(efforts);
                });
                self.pop();
                self.rebuild_model_pages();
            }
            Key::Click { row, .. } => {
                let len = self.model.efforts.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.efforts.click(index);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_modalities(&mut self, key: Key, id: &str, model: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.model.modalities.up(),
            Key::Down | Key::MouseWheelDown => self.model.modalities.down(),
            Key::PageUp => self.model.modalities.page(-1),
            Key::PageDown => self.model.modalities.page(1),
            Key::Home => self.model.modalities.selected = 0,
            Key::End => self.model.modalities.selected = MODALITY_ROWS - 1,
            Key::Space | Key::Tab => self.model.modalities.toggle(),
            Key::Enter => {
                let (input, output) = self.model.modalities.selection();
                self.edit_settings(id, model, "Modalities saved", |settings| {
                    settings.input_modalities = input;
                    settings.output_modalities = output;
                });
                self.pop();
                self.rebuild_model_pages();
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_capabilities(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.capabilities, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let row = self.model.capabilities.selected;
                let capabilities = self
                    .model_settings_of(id, model)
                    .capabilities
                    .unwrap_or_default();
                let current = match row {
                    0 => capabilities.tool_calling,
                    1 => capabilities.parallel_tool_calls,
                    2 => capabilities.streaming,
                    3 => capabilities.structured_output,
                    4 => capabilities.system_message,
                    _ => capabilities.prompt_caching,
                };
                let next = cycle_tristate(current);
                self.edit_settings(id, model, "Capability saved", |settings| {
                    let capabilities = settings
                        .capabilities
                        .get_or_insert_with(Capabilities::default);
                    match row {
                        0 => capabilities.tool_calling = next,
                        1 => capabilities.parallel_tool_calls = next,
                        2 => capabilities.streaming = next,
                        3 => capabilities.structured_output = next,
                        4 => capabilities.system_message = next,
                        _ => capabilities.prompt_caching = next,
                    }
                });
            }
            Key::Click { row, .. } => {
                let len = self.model.capabilities.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.capabilities.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_mapping(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.mapping, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let index = self.model.mapping.selected;
                let thinking = self
                    .model_settings_of(id, model)
                    .thinking
                    .unwrap_or_default();
                let efforts = supported_efforts(&thinking);
                let Some(effort) = efforts.get(index).copied() else {
                    return true;
                };
                let seed = thinking
                    .mapping
                    .get(&effort)
                    .map(EffortValue::label)
                    .unwrap_or_default();
                self.start_edit(seed);
            }
            Key::Click { row, .. } => {
                let len = self.model.mapping.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.mapping.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_pricing(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.pricing, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let pricing = self
                    .model_settings_of(id, model)
                    .pricing
                    .unwrap_or_default();
                let seed = match self.model.pricing.selected {
                    0 => pricing.input_per_million,
                    1 => pricing.output_per_million,
                    2 => pricing.cache_read_per_million,
                    _ => pricing.cache_write_per_million,
                };
                self.start_edit(seed.map(|price| format!("{price}")).unwrap_or_default());
            }
            // The pricing page carries a title line: its body starts at row 5.
            Key::Click { row, .. } => {
                let len = self.model.pricing.len();
                if let Some(index) = simple_click(5, row, len) {
                    self.model.pricing.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_advanced(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.advanced, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => match self.model.advanced.selected {
                0..=3 => {
                    let advanced = self
                        .model_settings_of(id, model)
                        .advanced
                        .unwrap_or_default();
                    let seed = match self.model.advanced.selected {
                        0 => advanced.temperature.map(|value| format!("{value}")),
                        1 => advanced.top_p.map(|value| format!("{value}")),
                        2 => advanced.max_retries.map(|value| value.to_string()),
                        _ => advanced.request_timeout_secs.map(|value| value.to_string()),
                    };
                    self.start_edit(seed.unwrap_or_default());
                }
                4 => self.open_model_page(Page::ModelHeaders {
                    id: id.to_owned(),
                    model: model.to_owned(),
                }),
                5 => self.open_model_page(Page::ModelParams {
                    id: id.to_owned(),
                    model: model.to_owned(),
                }),
                _ => self.open_model_page(Page::ModelCompatibility {
                    id: id.to_owned(),
                    model: model.to_owned(),
                }),
            },
            Key::Click { row, .. } => {
                let len = self.model.advanced.len();
                if let Some(index) = simple_click(3, row, len) {
                    self.model.advanced.click(index, MODEL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_model_compatibility(&mut self, key: Key, id: &str, model: &str) -> bool {
        if settings_nav(&mut self.model.compatibility, key, MODEL_VISIBLE) {
            return true;
        }
        match key {
            Key::Enter => {
                let row = self.model.compatibility.selected;
                let compatibility = self
                    .model_settings_of(id, model)
                    .advanced
                    .and_then(|advanced| advanced.compatibility)
                    .unwrap_or_default();
                let current = match row {
                    0 => compatibility.max_tokens_field,
                    1 => compatibility.json_mode,
                    _ => compatibility.omit_empty_system,
                };
                let next = cycle_tristate(current);
                self.edit_settings(id, model, "Compatibility saved", |settings| {
                    let advanced = settings.advanced.get_or_insert_with(Advanced::default);
                    let compatibility = advanced
                        .compatibility
                        .get_or_insert_with(Compatibility::default);
                    match row {
                        0 => compatibility.max_tokens_field = next,
                        1 => compatibility.json_mode = next,
                        _ => compatibility.omit_empty_system = next,
                    }
                });
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Header / extra-parameter editor: `enter edit`, `del remove`, add action.
    fn handle_model_keys(&mut self, key: Key, rows: KeyRows, id: &str, model: &str) -> bool {
        let navigated = match rows {
            KeyRows::Headers => select_nav(&mut self.model.headers, key, KEY_ROW_VISIBLE),
            KeyRows::Params => select_nav(&mut self.model.params, key, KEY_ROW_VISIBLE),
        };
        if navigated {
            return true;
        }
        let (len, selected, label, note) = match rows {
            KeyRows::Headers => (
                self.model.headers.len(),
                self.model.headers.selected,
                self.model
                    .headers
                    .selected_row()
                    .map(|row| row.label.clone())
                    .unwrap_or_default(),
                self.model
                    .headers
                    .selected_row()
                    .map(|row| row.note.clone())
                    .unwrap_or_default(),
            ),
            KeyRows::Params => (
                self.model.params.len(),
                self.model.params.selected,
                self.model
                    .params
                    .selected_row()
                    .map(|row| row.label.clone())
                    .unwrap_or_default(),
                self.model
                    .params
                    .selected_row()
                    .map(|row| row.note.clone())
                    .unwrap_or_default(),
            ),
        };
        let add_row = len.saturating_sub(1);
        match key {
            Key::Enter => {
                if selected >= add_row {
                    self.model.pending = None;
                    self.start_edit(String::new());
                } else {
                    self.model.pending = Some(label);
                    self.start_edit(note);
                }
            }
            Key::Delete => {
                if selected < add_row {
                    self.remove_key(rows, &label, id, model);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.model.pending = None;
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Remove one header/parameter row and persist.
    fn remove_key(&mut self, rows: KeyRows, name: &str, id: &str, model: &str) {
        let name = name.to_owned();
        self.edit_settings(id, model, "Removed", move |settings| {
            let advanced = settings.advanced.get_or_insert_with(Advanced::default);
            match rows {
                KeyRows::Headers => {
                    advanced.headers.remove(&name);
                }
                KeyRows::Params => {
                    advanced.extra_params.remove(&name);
                }
            }
        });
    }

    fn handle_model_delete(&mut self, key: Key, id: &str, model: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.model.confirm.up(),
            Key::Down | Key::MouseWheelDown => self.model.confirm.down(),
            Key::Enter => {
                if self.model.confirm.is_cancel() {
                    self.set_status(None);
                    self.pop();
                    return true;
                }
                let label = model.to_owned();
                let mut next = self.config.clone();
                next.remove_model(id, model);
                if self.commit_config(next, &format!("{label} deleted")) {
                    while self.model_key().is_some() {
                        if !self.pop() {
                            break;
                        }
                    }
                    self.manage.rebuild_models(&self.config, id);
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(DELETE_MODEL_TOP).filter(|index| *index < 2) {
                    self.model.confirm.selected = index;
                }
            }
            Key::Esc | Key::CtrlC => {
                self.set_status(None);
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Inline choice list: navigate, then commit on `Enter`.
    fn handle_model_choice(&mut self, key: Key, choice: Choice, id: &str, model: &str) -> bool {
        let len = choice.options().len();
        match key {
            Key::Up | Key::MouseWheelUp => {
                self.model.chosen = if self.model.chosen == 0 {
                    len - 1
                } else {
                    self.model.chosen - 1
                };
            }
            Key::Down | Key::MouseWheelDown => {
                self.model.chosen = if self.model.chosen + 1 >= len {
                    0
                } else {
                    self.model.chosen + 1
                };
            }
            Key::PageUp | Key::Home => self.model.chosen = 0,
            Key::PageDown | Key::End => self.model.chosen = len - 1,
            Key::Enter => self.commit_choice(choice, id, model),
            Key::Click { row, .. } => {
                if let Some(index) = simple_click(3, row, len) {
                    self.model.chosen = index;
                }
            }
            Key::Esc | Key::CtrlC => {
                self.model.choice = None;
                self.set_status(None);
            }
            _ => {}
        }
        true
    }

    /// Apply the highlighted choice, or open the path editor for `Custom`.
    fn commit_choice(&mut self, choice: Choice, id: &str, model: &str) {
        let chosen = self.model.chosen.min(choice.options().len() - 1);
        match choice {
            Choice::Protocol => {
                self.model.choice = None;
                let api = match chosen {
                    0 => None,
                    1 => Some(Api::ChatCompletions),
                    _ => Some(Api::Responses),
                };
                self.edit_settings(id, model, "API protocol saved", |settings| {
                    settings.api = api
                });
            }
            Choice::DefaultEffort => {
                self.model.choice = None;
                let effort = match chosen {
                    0 => None,
                    index => Some(Effort::ALL[index - 1]),
                };
                self.edit_settings(id, model, "Default effort saved", |settings| {
                    settings
                        .thinking
                        .get_or_insert_with(Thinking::default)
                        .default_effort = effort;
                });
            }
            Choice::RequestFormat => {
                if chosen == 4 {
                    // `Custom` needs a dotted path before anything is written.
                    let current = self
                        .model_settings_of(id, model)
                        .thinking
                        .and_then(|thinking| match thinking.format {
                            Some(RequestFormat::Custom(path)) => Some(path),
                            _ => None,
                        })
                        .unwrap_or_default();
                    self.model.choice = None;
                    self.start_edit(current);
                    return;
                }
                self.model.choice = None;
                let format = match chosen {
                    0 => RequestFormat::Auto,
                    1 => RequestFormat::ReasoningEffort,
                    2 => RequestFormat::ReasoningEffortNested,
                    _ => RequestFormat::ThinkingBudget,
                };
                self.edit_settings(id, model, "Request format saved", |settings| {
                    settings
                        .thinking
                        .get_or_insert_with(Thinking::default)
                        .format = Some(format);
                });
            }
        }
    }

    /// Route one key press for the `Manage provider` pages.
    pub(crate) fn rebuild_delete(&mut self) {
        self.manage.rebuild_delete(&self.config);
    }

    /// Route one key press for the delete pages (root `Delete provider`).
    pub(crate) fn handle_delete(&mut self, key: Key) -> bool {
        let page = self.current().clone();
        match page {
            Page::DeletePick => self.handle_delete_pick(key),
            Page::DeleteConfirm { id } => self.handle_delete_confirm(key, &id),
            _ => true,
        }
    }

    fn handle_manage_list(&mut self, key: Key) -> bool {
        match key {
            Key::Char(character) => {
                self.manage.query.insert(character);
                self.manage.rebuild_list(&self.config);
            }
            Key::Space => {
                self.manage.query.insert(' ');
                self.manage.rebuild_list(&self.config);
            }
            Key::Backspace => {
                self.manage.query.backspace();
                self.manage.rebuild_list(&self.config);
            }
            Key::Delete => {
                self.manage.query.delete();
                self.manage.rebuild_list(&self.config);
            }
            Key::Left => self.manage.query.left(),
            Key::Right => self.manage.query.right(),
            Key::Up | Key::MouseWheelUp => self.manage.list.up(MANAGE_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.manage.list.down(MANAGE_VISIBLE),
            Key::PageUp => self.manage.list.page(-1, MANAGE_VISIBLE),
            Key::PageDown => self.manage.list.page(1, MANAGE_VISIBLE),
            Key::Home => self.manage.list.home(),
            Key::End => self.manage.list.end(),
            Key::Enter => {
                let Some(id) = self.manage.ids.get(self.manage.list.selected).cloned() else {
                    return true;
                };
                self.set_status(None);
                self.manage.rebuild_detail(&self.config, &id);
                self.push(Page::Detail(id));
            }
            // Title + blank + search row precede the provider rows.
            Key::Click { row, .. } => {
                // Title (1), blank (2), search row (3) and blank (4) precede
                // the provider rows, which start at block row 5.
                if row >= 5 {
                    let start = self.manage.list.scroll_top();
                    let index = start + row - 5;
                    if index < self.manage.list.len() {
                        self.manage.list.click(index, MANAGE_VISIBLE);
                    }
                }
            }
            Key::CtrlC => {
                if self.manage.query.is_empty() {
                    self.pop();
                } else {
                    self.manage.query.clear();
                    self.manage.rebuild_list(&self.config);
                }
            }
            Key::Esc => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_detail(&mut self, key: Key, id: &str) -> bool {
        if self.manage.detail.is_empty() {
            return true;
        }
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.detail.up(DETAIL_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.manage.detail.down(DETAIL_VISIBLE),
            Key::PageUp => self.manage.detail.page(-1, DETAIL_VISIBLE),
            Key::PageDown => self.manage.detail.page(1, DETAIL_VISIBLE),
            Key::Home => self.manage.detail.home(),
            Key::End => self.manage.detail.end(),
            Key::Enter => self.open_detail_row(id),
            // Title + blank precede the settings rows; the blank line before
            // the commands is not clickable.
            Key::Click { row, .. } => {
                if let Some(body) = row.checked_sub(3) {
                    let start = self.manage.detail.scroll_top();
                    // The blank row that separates the commands shifts every
                    // command row by one once it is inside the viewport.
                    let blank = DETAIL_FIRST_ACTION.saturating_sub(start);
                    let index = if DETAIL_FIRST_ACTION < start {
                        start + body
                    } else if body == blank {
                        return true;
                    } else if body < blank {
                        start + body
                    } else {
                        start + body - 1
                    };
                    self.manage.detail.click(index, DETAIL_VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                if self.manage.busy() {
                    // Leaving abandons the test: the reply must not touch the
                    // frame of whatever page comes next.
                    self.manage.cancel_test();
                    self.set_status(None);
                }
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// `Enter` on a detail row: open the matching editor or page.
    fn open_detail_row(&mut self, id: &str) {
        let Some(provider) = self.config.providers.get(id).cloned() else {
            return;
        };
        let Some(row) = self.manage.detail.selected_row().cloned() else {
            return;
        };
        match row.label.as_str() {
            "Name" => {
                self.manage.edit.set(provider.display(id));
                self.push(Page::DetailName(id.to_owned()));
            }
            "Protocol" => {
                let selected = match provider.api {
                    Api::ChatCompletions => 0,
                    Api::Responses => 1,
                };
                self.manage.protocol = Select::new(
                    PROTOCOLS
                        .iter()
                        .map(|(label, _)| Row::new(*label))
                        .collect(),
                );
                self.manage.protocol.click(selected, PROTOCOLS.len());
                self.push(Page::DetailProtocol(id.to_owned()));
            }
            "Base URL" => {
                self.manage.edit.set(provider.base_url);
                self.push(Page::DetailBaseUrl(id.to_owned()));
            }
            "Authentication" => {
                self.manage.auth = Select::new(vec![
                    Row::new("Replace API key"),
                    Row::new("Use environment variable"),
                    Row::new("Remove authentication"),
                ]);
                self.set_status(None);
                self.push(Page::DetailAuth(id.to_owned()));
            }
            "Headers" => {
                self.manage.rebuild_headers(&self.config, id);
                self.set_status(None);
                self.push(Page::DetailHeaders(id.to_owned()));
            }
            "Models" => {
                self.manage.rebuild_models(&self.config, id);
                self.push(Page::Models(id.to_owned()));
            }
            "Test connection" => {
                self.set_status(Some("Testing connection…".to_owned()));
                self.manage.start_test(&provider);
            }
            "Duplicate provider" => self.duplicate_provider(id),
            "Delete provider" => {
                self.manage.confirm = Confirm::new();
                self.set_status(None);
                self.push(Page::DeleteConfirm { id: id.to_owned() });
            }
            _ => {}
        }
    }

    fn handle_detail_name(&mut self, key: Key, id: &str) -> bool {
        if text_edit(&mut self.manage.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let name = self.manage.edit.value().trim().to_owned();
                if name.is_empty() {
                    self.set_status(Some("Provider name is required".to_owned()));
                    return true;
                }
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.name = Some(name);
                if self.persist_provider(id, provider, "Name saved") {
                    self.pop();
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.edit.is_empty() {
                    self.pop();
                } else {
                    self.manage.edit.clear();
                }
            }
            _ => {}
        }
        true
    }

    fn handle_detail_protocol(&mut self, key: Key, id: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.protocol.up(PROTOCOLS.len()),
            Key::Down | Key::MouseWheelDown => self.manage.protocol.down(PROTOCOLS.len()),
            Key::Home => self.manage.protocol.home(),
            Key::End => self.manage.protocol.end(),
            Key::Enter => {
                let (_, spec) = PROTOCOLS[self.manage.protocol.selected.min(PROTOCOLS.len() - 1)];
                let api = Api::from_str(spec).unwrap_or(Api::ChatCompletions);
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.api = api;
                if self.persist_provider(id, provider, "Protocol saved") {
                    self.pop();
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row
                    .checked_sub(LIST_TOP)
                    .filter(|index| *index < PROTOCOLS.len())
                {
                    self.manage.protocol.click(index, PROTOCOLS.len());
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_detail_base_url(&mut self, key: Key, id: &str) -> bool {
        if text_edit(&mut self.manage.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let base_url = self.manage.edit.value().trim().to_owned();
                if let Err(error) = validate_base_url(&base_url) {
                    self.set_status(Some(error.to_string()));
                    return true;
                }
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.base_url = base_url;
                if self.persist_provider(id, provider, "Base URL saved") {
                    self.pop();
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.edit.is_empty() {
                    self.pop();
                } else {
                    self.manage.edit.clear();
                }
            }
            _ => {}
        }
        true
    }

    /// `Esc` never deletes: only the explicit `Delete provider` row does.
    fn handle_delete_pick(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.delete_list.up(VISIBLE),
            Key::Down | Key::MouseWheelDown => self.manage.delete_list.down(VISIBLE),
            Key::PageUp => self.manage.delete_list.page(-1, VISIBLE),
            Key::PageDown => self.manage.delete_list.page(1, VISIBLE),
            Key::Home => self.manage.delete_list.home(),
            Key::End => self.manage.delete_list.end(),
            Key::Enter => {
                let Some(id) = self
                    .manage
                    .delete_ids
                    .get(self.manage.delete_list.selected)
                    .cloned()
                else {
                    return true;
                };
                self.manage.confirm = Confirm::new();
                self.set_status(None);
                self.push(Page::DeleteConfirm { id });
            }
            Key::Click { row, .. } => {
                if let Some(body) = row.checked_sub(DELETE_TOP) {
                    let start = self.manage.delete_list.scroll_top();
                    let index = start + body;
                    if index < self.manage.delete_ids.len() {
                        self.manage.delete_list.click(index, VISIBLE);
                    }
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_delete_confirm(&mut self, key: Key, id: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.confirm.up(),
            Key::Down | Key::MouseWheelDown => self.manage.confirm.down(),
            Key::Enter => {
                if self.manage.confirm.selected() == 0 {
                    // `Cancel` is the default: a stray Enter never deletes.
                    self.pop();
                } else {
                    self.delete_provider(id);
                }
            }
            // Title + blank + provider + model count + blank precede the
            // two action rows.
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(CONFIRM_TOP).filter(|index| *index < 2) {
                    self.manage.confirm.selected = index;
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Remove `id`, persist, repair `default_model` and leave the page that
    /// pointed at it.
    fn delete_provider(&mut self, id: &str) {
        let display = self
            .config
            .providers
            .get(id)
            .map(|provider| provider.display(id).to_owned())
            .unwrap_or_else(|| id.to_owned());
        let mut next = self.config.clone();
        next.providers.remove(id);
        // `default_model` must always name an existing provider/model: keep
        // it when it still resolves, otherwise move to the first remaining
        // model or clear it when nothing valid is left.
        if next.select(None).is_err() {
            next.default_model = next
                .providers
                .iter()
                .find_map(|(provider, entry)| {
                    entry
                        .models
                        .first()
                        .map(|model| format!("{provider}/{model}"))
                })
                .unwrap_or_default();
        }
        if self.commit_config(next, &format!("{display} deleted")) {
            self.manage.rebuild_list(&self.config);
            self.manage.rebuild_delete(&self.config);
            self.pop();
            // Never leave a detail page pointing at the deleted provider.
            while matches!(self.current(), Page::Detail(current) if current == id) {
                self.pop();
            }
        }
    }

    /// Authentication sub-page: `Type` (+ masked key) and the three actions.
    fn handle_detail_auth(&mut self, key: Key, id: &str) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.auth.up(3),
            Key::Down | Key::MouseWheelDown => self.manage.auth.down(3),
            Key::Home => self.manage.auth.home(),
            Key::End => self.manage.auth.end(),
            Key::Enter => {
                let Some(action) = self.manage.auth.selected_row().map(|row| row.label.clone())
                else {
                    return true;
                };
                match action.as_str() {
                    "Replace API key" => {
                        seed_secret(&mut self.manage.key, "");
                        self.set_status(None);
                        self.push(Page::DetailApiKey(id.to_owned()));
                    }
                    "Use environment variable" => {
                        let current = self
                            .config
                            .providers
                            .get(id)
                            .and_then(|provider| provider.api_key_env.clone())
                            .unwrap_or_default();
                        seed(&mut self.manage.edit, &current);
                        self.set_status(None);
                        self.push(Page::DetailEnvVar(id.to_owned()));
                    }
                    _ => {
                        let Some(mut provider) = self.config.providers.get(id).cloned() else {
                            return true;
                        };
                        provider.api_key = None;
                        provider.api_key_env = None;
                        // Drop any pending replacement secret as well.
                        self.manage.key.set(String::new());
                        self.persist_provider(id, provider, "Authentication removed");
                    }
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(LIST_TOP).filter(|index| *index < 3) {
                    self.manage.auth.click(index, 3);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Replace the inline secret. The plaintext only ever travels from the
    /// [`SecretInput`] into the provider struct.
    fn handle_detail_api_key(&mut self, key: Key, id: &str) -> bool {
        if secret_edit(&mut self.manage.key, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let secret = self.manage.key.expose().trim().to_owned();
                if secret.is_empty() {
                    self.set_status(Some("API key is required".to_owned()));
                    return true;
                }
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.api_key = Some(secret);
                // `api_key_env` wins over the inline key, so drop it when the
                // user explicitly switches to an inline secret.
                provider.api_key_env = None;
                if self.persist_provider(id, provider, "API key saved") {
                    self.pop();
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.key.is_empty() {
                    self.pop();
                } else {
                    self.manage.key.clear();
                }
            }
            _ => {}
        }
        true
    }

    /// Switch to an environment variable: the inline key is cleared so exactly
    /// one credential source remains.
    fn handle_detail_env_var(&mut self, key: Key, id: &str) -> bool {
        if text_edit(&mut self.manage.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let name = self.manage.edit.value().trim().to_owned();
                if name.is_empty() {
                    self.set_status(Some("Environment variable name is required".to_owned()));
                    return true;
                }
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.api_key_env = Some(name);
                provider.api_key = None;
                if self.persist_provider(id, provider, "Environment variable saved") {
                    self.pop();
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.edit.is_empty() {
                    self.pop();
                } else {
                    self.manage.edit.clear();
                }
            }
            _ => {}
        }
        true
    }

    /// Headers sub-page: `enter` edits, `del` removes immediately.
    fn handle_detail_headers(&mut self, key: Key, id: &str) -> bool {
        let names = ManageFlow::header_names(&self.config, id);
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.headers.up(HEADER_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.manage.headers.down(HEADER_VISIBLE),
            Key::PageUp => self.manage.headers.page(-1, HEADER_VISIBLE),
            Key::PageDown => self.manage.headers.page(1, HEADER_VISIBLE),
            Key::Home => self.manage.headers.home(),
            Key::End => self.manage.headers.end(),
            Key::Enter => {
                let selected = self.manage.headers.selected;
                let (index, name) = match names.get(selected) {
                    Some(name) => (Some(selected), name.clone()),
                    // The `+ Add header` action is the last row.
                    None => (None, String::new()),
                };
                seed(&mut self.manage.edit, &name);
                self.set_status(None);
                self.push(Page::DetailHeaderName {
                    id: id.to_owned(),
                    index,
                });
            }
            Key::Delete => {
                let selected = self.manage.headers.selected;
                let Some(name) = names.get(selected).cloned() else {
                    return true;
                };
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.headers.remove(&name);
                if self.persist_provider(id, provider, "Header removed") {
                    self.manage.rebuild_headers(&self.config, id);
                }
            }
            Key::Click { row, .. } => {
                if let Some(body) = row.checked_sub(3) {
                    let start = self.manage.headers.scroll_top();
                    // The blank line before the add action takes one row.
                    let blank = names.len().checked_sub(start);
                    let index = match blank {
                        Some(blank) if body == blank => return true,
                        Some(_) if body > names.len() - start => start + body - 1,
                        _ => start + body,
                    };
                    if index < self.manage.headers.len() {
                        self.manage.headers.click(index, HEADER_VISIBLE);
                    }
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Rename (or create) a header. The value page follows so `enter` on a
    /// header always walks through both fields.
    fn handle_detail_header_name(&mut self, key: Key, id: &str, index: Option<usize>) -> bool {
        if text_edit(&mut self.manage.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let name = self.manage.edit.value().trim().to_owned();
                if name.is_empty() {
                    self.set_status(Some("Header name is required".to_owned()));
                    return true;
                }
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                let value = match index {
                    Some(index) => {
                        let Some(old) = ManageFlow::header_names(&self.config, id)
                            .get(index)
                            .cloned()
                        else {
                            return true;
                        };
                        provider.headers.remove(&old).unwrap_or_default()
                    }
                    None => String::new(),
                };
                provider.headers.insert(name.clone(), value.clone());
                if self.persist_provider(id, provider, "Header saved") {
                    self.pop();
                    seed(&mut self.manage.edit, &value);
                    self.push(Page::DetailHeaderValue {
                        id: id.to_owned(),
                        name,
                    });
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.edit.is_empty() {
                    self.pop();
                } else {
                    self.manage.edit.clear();
                }
            }
            _ => {}
        }
        true
    }

    fn handle_detail_header_value(&mut self, key: Key, id: &str, name: &str) -> bool {
        if text_edit(&mut self.manage.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => {
                let value = self.manage.edit.value().to_owned();
                let Some(mut provider) = self.config.providers.get(id).cloned() else {
                    return true;
                };
                provider.headers.insert(name.to_owned(), value);
                if self.persist_provider(id, provider, "Header saved") {
                    self.pop();
                }
            }
            Key::Esc => {
                self.pop();
            }
            Key::CtrlC => {
                if self.manage.edit.is_empty() {
                    self.pop();
                } else {
                    self.manage.edit.clear();
                }
            }
            _ => {}
        }
        true
    }

    fn handle_models_page(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.manage.models.up(MODEL_VISIBLE),
            Key::Down | Key::MouseWheelDown => self.manage.models.down(MODEL_VISIBLE),
            Key::PageUp => self.manage.models.page(-1, MODEL_VISIBLE),
            Key::PageDown => self.manage.models.page(1, MODEL_VISIBLE),
            Key::Home => self.manage.models.home(),
            Key::End => self.manage.models.end(),
            Key::Enter => {
                let Page::Models(id) = self.current().clone() else {
                    return true;
                };
                let Some(model) = self
                    .manage
                    .models
                    .selected_row()
                    .map(|row| row.label.clone())
                else {
                    return true;
                };
                self.model.confirm = Confirm::new();
                self.push(Page::ModelDetail { id, model });
                self.rebuild_model_pages();
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// Write `provider` under `id`, publish it through the saved channel and
    /// refresh the manage/detail views. Returns `true` on success; on error the
    /// status line carries the message and the page stays open.
    fn persist_provider(&mut self, id: &str, provider: Provider, message: &str) -> bool {
        let mut next = self.config.clone();
        next.providers.insert(id.to_owned(), provider);
        if self.commit_config(next, message) {
            self.manage.rebuild_list(&self.config);
            self.manage.rebuild_detail(&self.config, id);
            self.manage.rebuild_headers(&self.config, id);
            true
        } else {
            false
        }
    }

    /// Copy the provider under the next free id based on its display name and
    /// open the copy's detail page.
    fn duplicate_provider(&mut self, id: &str) {
        let Some(source) = self.config.providers.get(id).cloned() else {
            return;
        };
        let display = source.display(id).to_owned();
        let new_id = self.config.unique_id(&display);
        let mut copy = source;
        copy.name = Some(format!("{display} copy"));
        if self.persist_provider(&new_id, copy, "Provider duplicated") {
            self.manage.rebuild_detail(&self.config, &new_id);
            self.push(Page::Detail(new_id));
        }
    }

    // -- pages ------------------------------------------------------------

    fn handle_protocol(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.add.protocol.up(2),
            Key::Down | Key::MouseWheelDown => self.add.protocol.down(2),
            Key::Home => self.add.protocol.home(),
            Key::End => self.add.protocol.end(),
            Key::Enter => {
                if self.add.protocol.selected > 0 {
                    self.add.dirty = true;
                }
                self.push(Page::AddName);
            }
            Key::Click { row, .. } => {
                if let Some(index) = row
                    .checked_sub(LIST_TOP)
                    .filter(|index| *index < PROTOCOLS.len())
                {
                    self.add.protocol.click(index, PROTOCOLS.len());
                }
            }
            // Esc leaves the first page of the flow: back to the root menu,
            // which keeps the draft (re-entering resumes it), so ask first
            // when anything was modified.
            Key::Esc => {
                if self.add.dirty {
                    self.push(Page::UnsavedChanges);
                } else {
                    self.pop();
                }
            }
            // Ctrl+C is an abort: from the first page it closes the wizard
            // (after the same confirmation), never the application.
            Key::CtrlC => {
                if self.add.dirty {
                    self.push(Page::UnsavedChanges);
                } else {
                    return false;
                }
            }
            _ => {}
        }
        true
    }

    fn handle_name(&mut self, key: Key) -> bool {
        match text_edit(&mut self.add.name, key) {
            Some(changed) => self.touch(changed),
            None => match key {
                Key::Enter => self.push(Page::AddBaseUrl),
                Key::Esc => {
                    self.pop();
                }
                Key::CtrlC => self.clear_or_back(ClearTarget::Name),
                _ => {}
            },
        }
        true
    }

    fn handle_base_url(&mut self, key: Key) -> bool {
        match text_edit(&mut self.add.base_url, key) {
            Some(changed) => self.touch(changed),
            None => match key {
                Key::Enter => {
                    self.set_status(None);
                    self.push(Page::AddAuth);
                }
                Key::Esc => {
                    self.pop();
                }
                Key::CtrlC => self.clear_or_back(ClearTarget::BaseUrl),
                _ => {}
            },
        }
        true
    }

    fn handle_auth(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.add.auth.up(3),
            Key::Down | Key::MouseWheelDown => self.add.auth.down(3),
            Key::Home => self.add.auth.home(),
            Key::End => self.add.auth.end(),
            Key::Enter => {
                let choice = match self.add.auth.selected {
                    0 => AuthChoice::Key,
                    1 => AuthChoice::Env,
                    _ => AuthChoice::None,
                };
                if self.add.auth_choice != choice {
                    self.add.auth_choice = choice;
                    self.add.dirty = true;
                }
                match choice {
                    AuthChoice::Key => self.push(Page::AddKey),
                    AuthChoice::Env => self.push(Page::AddEnvVar),
                    // No credentials: clear both stored forms and go straight
                    // to the models step.
                    AuthChoice::None => {
                        self.add.key.clear();
                        self.add.env.clear();
                        self.push(Page::AddModels);
                    }
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(LIST_TOP).filter(|index| *index < 3) {
                    self.add.auth.click(index, 3);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_key_page(&mut self, key: Key) -> bool {
        match secret_edit(&mut self.add.key, key) {
            Some(changed) => self.touch(changed),
            None => match key {
                Key::Enter => self.push(Page::AddModels),
                Key::Esc => {
                    self.pop();
                }
                Key::CtrlC => self.clear_or_back(ClearTarget::Key),
                _ => {}
            },
        }
        true
    }

    fn handle_env_page(&mut self, key: Key) -> bool {
        match text_edit(&mut self.add.env, key) {
            Some(changed) => self.touch(changed),
            None => match key {
                Key::Enter => self.push(Page::AddModels),
                Key::Esc => {
                    self.pop();
                }
                Key::CtrlC => self.clear_or_back(ClearTarget::Env),
                _ => {}
            },
        }
        true
    }

    fn handle_models(&mut self, key: Key) -> bool {
        let actions = 3;
        match key {
            Key::Up | Key::MouseWheelUp => self.add.models.up(VISIBLE),
            Key::Down | Key::MouseWheelDown => self.add.models.down(VISIBLE),
            Key::PageUp => self.add.models.page(-1, VISIBLE),
            Key::PageDown => self.add.models.page(1, VISIBLE),
            Key::Home => self.add.models.home(),
            Key::End => self.add.models.end(),
            Key::Enter => match self.add.models.selected {
                0 => self.open_fetch(),
                1 => self.push(Page::AddModelsManual),
                // Skip for now (and Enter on an already listed model) both
                // continue to the review step.
                _ => self.push(Page::AddReview),
            },
            Key::Delete => {
                let index = self.add.models.selected;
                if index >= actions && index - actions < self.add.model_ids.len() {
                    self.add.model_ids.remove(index - actions);
                    self.add.rebuild_models();
                    self.add.dirty = true;
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row
                    .checked_sub(LIST_TOP)
                    .filter(|index| *index < self.add.models.len())
                {
                    self.add.models.click(index, VISIBLE);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_manual(&mut self, key: Key) -> bool {
        match text_edit(&mut self.add.manual, key) {
            Some(changed) => self.touch(changed),
            None => match key {
                Key::Enter => {
                    let ids = parse_ids(self.add.manual.value());
                    if ids.is_empty() {
                        // Nothing left to type: continue to the review.
                        self.push(Page::AddReview);
                    } else if self.add.add_models(&ids) {
                        self.add.manual.clear();
                        self.add.dirty = true;
                    } else {
                        self.add.manual.clear();
                    }
                }
                Key::Esc => {
                    self.pop();
                }
                Key::CtrlC => self.clear_or_back(ClearTarget::Manual),
                _ => {}
            },
        }
        true
    }

    fn handle_review(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp => self.add.review.up(3),
            Key::Down | Key::MouseWheelDown => self.add.review.down(3),
            Key::Home => self.add.review.home(),
            Key::End => self.add.review.end(),
            Key::Enter => match self.add.review.selected {
                0 => return self.save_provider(),
                1 => self.pop_to(&Page::AddName),
                2 => {
                    if self.add.dirty {
                        self.push(Page::UnsavedChanges);
                    } else {
                        return false;
                    }
                }
                _ => {}
            },
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(REVIEW_TOP).filter(|index| *index < 3) {
                    self.add.review.click(index, 3);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    fn handle_fetch(&mut self, key: Key) -> bool {
        if self.add.fetch_state.is_loading() {
            match key {
                Key::Esc | Key::CtrlC => self.cancel_fetch_and_back(),
                _ => {}
            }
            return true;
        }
        if self.add.fetch_state.is_failed() {
            self.handle_fetch_failure(key);
        } else {
            self.handle_fetch_ready(key);
        }
        true
    }

    /// `Esc` while loading: abandon the result and return to the model choice.
    fn cancel_fetch_and_back(&mut self) {
        self.add.cancel_fetch();
        self.pop();
    }

    fn handle_fetch_failure(&mut self, key: Key) {
        let actions = 5;
        match key {
            Key::Up | Key::MouseWheelUp => self.add.fetch_actions.up(actions),
            Key::Down | Key::MouseWheelDown => self.add.fetch_actions.down(actions),
            Key::PageUp => self.add.fetch_actions.page(-1, actions),
            Key::PageDown => self.add.fetch_actions.page(1, actions),
            Key::Home => self.add.fetch_actions.home(),
            Key::End => self.add.fetch_actions.end(),
            Key::Enter => self.fetch_action(),
            Key::Click { row, .. } => {
                if let Some(index) = row
                    .checked_sub(FAILURE_TOP)
                    .filter(|index| *index < actions)
                {
                    self.add.fetch_actions.click(index, actions);
                }
            }
            Key::Esc | Key::CtrlC => {
                self.add.cancel_fetch();
                self.pop();
            }
            _ => {}
        }
    }

    /// Run the selected failure action.
    fn fetch_action(&mut self) {
        match self.add.fetch_actions.selected {
            0 => self.add.start_fetch(),
            1 => self.edit_api_key(),
            2 => {
                self.pop_to(&Page::AddBaseUrl);
            }
            3 => {
                self.pop_to(&Page::AddModels);
                self.push(Page::AddModelsManual);
            }
            _ => {
                self.pop_to(&Page::AddModels);
                self.push(Page::AddReview);
            }
        }
    }

    /// Jump to the key page, adding it to the stack when the flow skipped it
    /// (authentication was env var or none).
    fn edit_api_key(&mut self) {
        self.add.auth_choice = AuthChoice::Key;
        self.add.auth.click(0, 3);
        self.add.dirty = true;
        if self.pages.contains(&Page::AddKey) {
            self.pop_to(&Page::AddKey);
        } else {
            self.pop_to(&Page::AddAuth);
            self.push(Page::AddKey);
        }
    }

    fn handle_fetch_ready(&mut self, key: Key) {
        match key {
            Key::Up | Key::MouseWheelUp => self.add.fetch_models.up(),
            Key::Down | Key::MouseWheelDown => self.add.fetch_models.down(),
            Key::PageUp => self.add.fetch_models.page(-1, VISIBLE),
            Key::PageDown => self.add.fetch_models.page(1, VISIBLE),
            Key::Home => self.add.fetch_models.home(),
            Key::End => self.add.fetch_models.end(),
            Key::Space => self.add.fetch_models.toggle(),
            Key::Tab => self.add.fetch_models.toggle_tab(),
            Key::CtrlA => self.add.fetch_models.select_all_filtered(),
            Key::CtrlD => self.add.fetch_models.clear_selection(),
            Key::Char(character) => {
                let mut query = self.add.fetch_models.query().to_owned();
                query.push(character);
                self.add.fetch_models.set_query(query);
            }
            Key::Backspace => {
                let mut query = self.add.fetch_models.query().to_owned();
                query.pop();
                self.add.fetch_models.set_query(query);
            }
            Key::Enter => {
                let ids: Vec<String> = self
                    .add
                    .fetch_models
                    .rows
                    .iter()
                    .filter(|row| row.checked)
                    .map(|row| row.label.clone())
                    .collect();
                if self.add.add_models(&ids) {
                    self.add.dirty = true;
                }
                self.push(Page::AddReview);
            }
            Key::Click { row, .. } => {
                let visible = self.add.fetch_models.view(VISIBLE).len();
                if let Some(index) = row
                    .checked_sub(SUCCESS_TOP)
                    .filter(|index| *index < visible)
                {
                    self.add.fetch_models.click(index);
                }
            }
            Key::Esc => {
                // Selection is retained in `fetch_models`, so re-entering the
                // page after a re-fetch keeps the previous query too.
                self.add.cancel_fetch();
                self.pop();
            }
            Key::CtrlC => {
                if self.add.fetch_models.query().is_empty() {
                    self.add.cancel_fetch();
                    self.pop();
                } else {
                    self.add.fetch_models.set_query(String::new());
                }
            }
            _ => {}
        }
    }

    fn handle_unsaved(&mut self, key: Key) -> bool {
        match key {
            Key::Up | Key::MouseWheelUp | Key::Down | Key::MouseWheelDown => {
                self.add.confirm.up();
            }
            Key::Enter => {
                if self.add.confirm.is_cancel() {
                    self.pop();
                } else {
                    return false;
                }
            }
            Key::Click { row, .. } => {
                if let Some(index) = row.checked_sub(LIST_TOP).filter(|index| *index < 2) {
                    self.add.confirm.selected = index;
                }
            }
            Key::Esc | Key::CtrlC => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    // -- shared helpers ---------------------------------------------------

    fn touch(&mut self, changed: bool) {
        if changed {
            self.add.dirty = true;
        }
    }

    /// Enter the model-fetch page and start a request for it.
    fn open_fetch(&mut self) {
        self.push(Page::AddFetch);
        self.add.start_fetch();
    }

    /// `Ctrl+C` semantics: clear the focused input when it has text, otherwise
    /// behave like `Esc`.
    fn clear_or_back(&mut self, target: ClearTarget) {
        match target {
            ClearTarget::Name if !self.add.name.is_empty() => {
                self.add.name.clear();
                self.add.name.cursor = 0;
                self.add.dirty = true;
            }
            ClearTarget::BaseUrl if !self.add.base_url.is_empty() => {
                self.add.base_url.clear();
                self.add.base_url.cursor = 0;
                self.add.dirty = true;
            }
            ClearTarget::Key if !self.add.key.is_empty() => {
                self.add.key.clear();
                self.add.dirty = true;
            }
            ClearTarget::Env if !self.add.env.is_empty() => {
                self.add.env.clear();
                self.add.env.cursor = 0;
                self.add.dirty = true;
            }
            ClearTarget::Manual if !self.add.manual.is_empty() => {
                self.add.manual.clear();
                self.add.manual.cursor = 0;
                self.add.dirty = true;
            }
            _ => {
                self.set_status(None);
                self.pop();
            }
        }
    }

    /// Validate, persist and hand the new config to the host. Returns `false`
    /// (close the wizard) only when the file was written.
    fn save_provider(&mut self) -> bool {
        let display = self.add.name.value().trim().to_owned();
        if display.is_empty() {
            self.set_status(Some("Provider name is required".to_owned()));
            return true;
        }
        let base_url = self.add.base_url.value().trim().to_owned();
        if let Err(error) = validate_base_url(&base_url) {
            self.set_status(Some(error.to_string()));
            return true;
        }
        let api_key = match self.add.auth_choice {
            AuthChoice::Key => {
                Some(self.add.key.expose().trim().to_owned()).filter(|key| !key.is_empty())
            }
            _ => None,
        };
        let api_key_env = match self.add.auth_choice {
            AuthChoice::Env => {
                Some(self.add.env.value().trim().to_owned()).filter(|name| !name.is_empty())
            }
            _ => None,
        };
        let id = self.config.unique_id(&display);
        let provider = Provider {
            name: Some(display),
            api: self.add.api(),
            base_url,
            api_key,
            api_key_env,
            models: self.add.model_ids.clone(),
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        };

        // Work on a copy: a failed write must not mutate the live config.
        let mut next = self.config.clone();
        next.providers.insert(id.clone(), provider.clone());
        // `default_model` must always name an existing provider/model. When it
        // does not, point it at the first model of the provider just saved;
        // a provider without models leaves it untouched.
        if next.select(None).is_err()
            && let Some(model) = provider.models.first()
        {
            next.default_model = format!("{id}/{model}");
        }
        !self.commit_config(next, "")
    }
}

// ---------------------------------------------------------------------------
// Model detail pages (behaviour B2)
// ---------------------------------------------------------------------------

/// Inline choice list opened by a settings row. It replaces the page body, so the
/// breadcrumb and hints keep exactly what the ticket maps for that page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    /// `Inherit`, `Chat Completions`, `Responses API`.
    Protocol,
    /// `Auto` plus the seven efforts.
    DefaultEffort,
    /// `Auto`, `reasoning_effort`, `reasoning.effort`, `Thinking budget`, `Custom`.
    RequestFormat,
}

impl Choice {
    fn options(self) -> &'static [&'static str] {
        match self {
            Choice::Protocol => &["Inherit", "Chat Completions", "Responses API"],
            Choice::DefaultEffort => &[
                "Auto", "Off", "Minimal", "Low", "Medium", "High", "XHigh", "Max",
            ],
            Choice::RequestFormat => &[
                "Auto",
                "reasoning_effort",
                "reasoning.effort",
                "Thinking budget",
                "Custom",
            ],
        }
    }
}

/// Two-section modality picker: `Input` offers five modalities, `Output` four.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModalityPicker {
    /// Checked flags for the nine rows, `Input` first.
    checked: [bool; MODALITY_ROWS],
    /// Flat cursor over the nine rows.
    selected: usize,
}

impl ModalityPicker {
    fn from_modalities(input: Option<&[Modality]>, output: Option<&[Modality]>) -> Self {
        let mut picker = Self::default();
        if let Some(input) = input {
            for (index, modality) in INPUT_MODALITIES.iter().enumerate() {
                picker.checked[index] = input.contains(modality);
            }
        }
        if let Some(output) = output {
            for (index, modality) in OUTPUT_MODALITIES.iter().enumerate() {
                picker.checked[MODALITY_OUTPUT + index] = output.contains(modality);
            }
        }
        picker
    }

    fn up(&mut self) {
        self.selected = if self.selected == 0 {
            MODALITY_ROWS - 1
        } else {
            self.selected - 1
        };
    }

    fn down(&mut self) {
        self.selected = if self.selected + 1 >= MODALITY_ROWS {
            0
        } else {
            self.selected + 1
        };
    }

    fn page(&mut self, delta: isize) {
        let target = self.selected as isize + delta * 5;
        self.selected = target.clamp(0, MODALITY_ROWS as isize - 1) as usize;
    }

    fn toggle(&mut self) {
        let index = self.selected.min(MODALITY_ROWS - 1);
        self.checked[index] = !self.checked[index];
    }

    /// `(input, output)`; an entirely empty section means `None` (unspecified).
    fn selection(&self) -> (Option<Vec<Modality>>, Option<Vec<Modality>>) {
        let input: Vec<Modality> = INPUT_MODALITIES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.checked[*index])
            .map(|(_, modality)| *modality)
            .collect();
        let output: Vec<Modality> = OUTPUT_MODALITIES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.checked[MODALITY_OUTPUT + *index])
            .map(|(_, modality)| *modality)
            .collect();
        (
            (!input.is_empty()).then_some(input),
            (!output.is_empty()).then_some(output),
        )
    }
}

/// Retained state of the model detail family: one list per page, the inline text
/// editor, the open choice list and the delete confirmation. Survives
/// `push`/`pop`, which restores the parent selection after `Esc`.
#[derive(Debug, Default)]
pub(crate) struct ModelFlow {
    detail: SettingsList,
    limits: SettingsList,
    thinking: SettingsList,
    efforts: MultiSelect,
    mapping: SettingsList,
    modalities: ModalityPicker,
    capabilities: SettingsList,
    pricing: SettingsList,
    advanced: SettingsList,
    headers: Select,
    params: Select,
    compatibility: SettingsList,
    confirm: Confirm,
    /// Scratch text field of the inline editors.
    edit: TextInput,
    /// An inline text editor is open on the selected row.
    editing: bool,
    /// Header/parameter key being typed (`None` while a new key is typed) or
    /// edited.
    pending: Option<String>,
    /// Open inline choice list.
    choice: Option<Choice>,
    /// Cursor inside the open choice list.
    chosen: usize,
}

impl ModelFlow {
    /// Rebuild every list from the live configuration, keeping each cursor.
    fn rebuild(&mut self, config: &Config, id: &str, model: &str) {
        let settings = config
            .model_settings(id, model)
            .cloned()
            .unwrap_or_default();
        let thinking = settings.thinking.clone().unwrap_or_default();
        let advanced = settings.advanced.clone().unwrap_or_default();

        let previous = self.detail.selected;
        self.detail = SettingsList::new(vec![
            SettingsRow::new("Display name", text_value(settings.display_name.as_deref())),
            SettingsRow::new("Model ID", model.to_owned()),
            SettingsRow::new(
                "API protocol",
                settings.api.map(protocol_value).unwrap_or("Inherit"),
            ),
            SettingsRow::new("Enabled", enabled_label(settings.enabled)),
            SettingsRow::new("Description", text_value(settings.description.as_deref())),
            SettingsRow::action("Token limits"),
            SettingsRow::action("Thinking"),
            SettingsRow::action("Modalities"),
            SettingsRow::action("Capabilities"),
            SettingsRow::action("Pricing"),
            SettingsRow::action("Advanced"),
            SettingsRow::action("Set as default"),
            SettingsRow::action("Duplicate model"),
            SettingsRow::action("Delete model"),
        ]);
        self.detail
            .click(previous.min(self.detail.len() - 1), MODEL_VISIBLE);

        let previous = self.limits.selected;
        self.limits = SettingsList::new(vec![
            SettingsRow::new(
                "Context window",
                tokens_label(settings.context_window, "Unset"),
            ),
            SettingsRow::new(
                "Max input tokens",
                tokens_label(settings.max_input_tokens, "Unset"),
            ),
            SettingsRow::new(
                "Max output tokens",
                tokens_label(settings.max_output_tokens, "Unset"),
            ),
            SettingsRow::new(
                "Default output limit",
                tokens_label(settings.default_output_tokens, "Auto"),
            ),
        ]);
        self.limits.click(previous.min(3), MODEL_VISIBLE);

        let supported = supported_efforts(&thinking);
        let previous = self.thinking.selected;
        self.thinking = SettingsList::new(vec![
            SettingsRow::new("Thinking support", tristate_label(thinking.support)),
            SettingsRow::new(
                "Default effort",
                thinking
                    .default_effort
                    .map(|effort| effort.label().to_owned())
                    .unwrap_or_else(|| "Auto".to_owned()),
            ),
            SettingsRow::new("Supported efforts", supported.len().to_string()),
            SettingsRow::action("Effort mapping"),
            SettingsRow::new("Request format", format_label(thinking.format.as_ref())),
            SettingsRow::new("Thinking budget", budget_label(thinking.budget)),
        ]);
        self.thinking
            .click(previous.min(self.thinking.len() - 1), MODEL_VISIBLE);

        // An unset `efforts` list offers all seven rows unchecked: checking a
        // row is what makes the list explicit.
        let checked_efforts = thinking.efforts.as_deref().unwrap_or(&[]);
        let previous = self.efforts.selected;
        self.efforts = MultiSelect::new(
            Effort::ALL
                .iter()
                .map(|effort| {
                    MultiRow::new(effort.label()).with_checked(checked_efforts.contains(effort))
                })
                .collect(),
        );
        self.efforts.selected = previous.min(Effort::ALL.len() - 1);

        let previous = self.mapping.selected;
        self.mapping = SettingsList::new(
            supported
                .iter()
                .map(|effort| {
                    SettingsRow::new(effort.label(), effort_value_label(&thinking, *effort))
                })
                .collect(),
        );
        if !self.mapping.is_empty() {
            self.mapping
                .click(previous.min(self.mapping.len() - 1), MODEL_VISIBLE);
        }

        self.modalities = ModalityPicker::from_modalities(
            settings.input_modalities.as_deref(),
            settings.output_modalities.as_deref(),
        );

        let capabilities = settings.capabilities.clone().unwrap_or_default();
        let previous = self.capabilities.selected;
        self.capabilities = SettingsList::new(vec![
            SettingsRow::new("Tool calling", tristate_label(capabilities.tool_calling)),
            SettingsRow::new(
                "Parallel tool calls",
                tristate_label(capabilities.parallel_tool_calls),
            ),
            SettingsRow::new("Streaming", tristate_label(capabilities.streaming)),
            SettingsRow::new(
                "Structured output",
                tristate_label(capabilities.structured_output),
            ),
            SettingsRow::new(
                "System message",
                tristate_label(capabilities.system_message),
            ),
            SettingsRow::new(
                "Prompt caching",
                tristate_label(capabilities.prompt_caching),
            ),
        ]);
        self.capabilities.click(previous.min(5), MODEL_VISIBLE);

        let pricing = settings.pricing.clone().unwrap_or_default();
        let previous = self.pricing.selected;
        self.pricing = SettingsList::new(vec![
            SettingsRow::new("Input", price_label(pricing.input_per_million)),
            SettingsRow::new("Output", price_label(pricing.output_per_million)),
            SettingsRow::new("Cache read", price_label(pricing.cache_read_per_million)),
            SettingsRow::new("Cache write", price_label(pricing.cache_write_per_million)),
        ]);
        self.pricing.click(previous.min(3), MODEL_VISIBLE);

        let previous = self.advanced.selected;
        self.advanced = SettingsList::new(vec![
            SettingsRow::new("Temperature", sampling_label(advanced.temperature)),
            SettingsRow::new("Top P", sampling_label(advanced.top_p)),
            SettingsRow::new(
                "Max retries",
                inherit_label(advanced.max_retries.map(|value| value.to_string())),
            ),
            SettingsRow::new(
                "Request timeout",
                inherit_label(
                    advanced
                        .request_timeout_secs
                        .map(|value| format!("{value}s")),
                ),
            ),
            SettingsRow::new("Custom headers", advanced.headers.len().to_string()),
            SettingsRow::new(
                "Extra request parameters",
                advanced.extra_params.len().to_string(),
            ),
            SettingsRow::action("Compatibility"),
        ]);
        self.advanced
            .click(previous.min(self.advanced.len() - 1), MODEL_VISIBLE);

        let previous = self.headers.selected;
        let mut rows: Vec<Row> = advanced
            .headers
            .iter()
            .map(|(name, value)| Row::new(name.clone()).with_note(value.clone()))
            .collect();
        rows.push(Row::new("+ Add header"));
        self.headers = Select::new(rows);
        self.headers
            .click(previous.min(self.headers.len() - 1), KEY_ROW_VISIBLE);

        let previous = self.params.selected;
        let mut rows: Vec<Row> = advanced
            .extra_params
            .iter()
            .map(|(name, value)| Row::new(name.clone()).with_note(toml_scalar_label(value)))
            .collect();
        rows.push(Row::new("+ Add parameter"));
        self.params = Select::new(rows);
        self.params
            .click(previous.min(self.params.len() - 1), KEY_ROW_VISIBLE);

        let compatibility = advanced.compatibility.clone().unwrap_or_default();
        let previous = self.compatibility.selected;
        self.compatibility = SettingsList::new(vec![
            SettingsRow::new(
                "Max tokens field",
                tristate_label(compatibility.max_tokens_field),
            ),
            SettingsRow::new("JSON mode", tristate_label(compatibility.json_mode)),
            SettingsRow::new(
                "Omit empty system message",
                tristate_label(compatibility.omit_empty_system),
            ),
        ]);
        self.compatibility.click(previous.min(2), MODEL_VISIBLE);
    }
}

/// Value column of a free-text row; blank and unset both read `Unset`.
fn text_value(value: Option<&str>) -> String {
    match value.map(str::trim) {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ => "Unset".to_owned(),
    }
}

/// Only `Some(false)` disables a model; `None` means enabled.
fn enabled_label(value: Option<bool>) -> &'static str {
    if value == Some(false) {
        "Disabled"
    } else {
        "Enabled"
    }
}

/// Token counts are grouped with `,` so `1048576` reads `1,048,576`.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn tokens_label(value: Option<NonZeroU64>, fallback: &str) -> String {
    value
        .map(|tokens| grouped(tokens.get()))
        .unwrap_or_else(|| fallback.to_owned())
}

fn tristate_label(value: Option<Tristate>) -> &'static str {
    match value {
        Some(Tristate::Enabled) => "Enabled",
        Some(Tristate::Disabled) => "Disabled",
        _ => "Auto",
    }
}

fn inherit_label(value: Option<String>) -> String {
    value.unwrap_or_else(|| "Inherit".to_owned())
}

fn sampling_label(value: Option<f32>) -> String {
    value
        .map(|number| format!("{number}"))
        .unwrap_or_else(|| "Auto".to_owned())
}

fn price_label(value: Option<f64>) -> String {
    value
        .map(|price| format!("${price:.2}"))
        .unwrap_or_else(|| "Unset".to_owned())
}

fn format_label(format: Option<&RequestFormat>) -> String {
    match format {
        None | Some(RequestFormat::Auto) => "Auto".to_owned(),
        Some(RequestFormat::ReasoningEffort) => "reasoning_effort".to_owned(),
        Some(RequestFormat::ReasoningEffortNested) => "reasoning.effort".to_owned(),
        Some(RequestFormat::ThinkingBudget) => "Thinking budget".to_owned(),
        Some(RequestFormat::Custom(path)) => format!("Custom · {path}"),
    }
}

fn budget_label(budget: Option<Budget>) -> String {
    match budget {
        None | Some(Budget::Auto) => "Auto".to_owned(),
        Some(Budget::Fixed(tokens)) => tokens.get().to_string(),
    }
}

/// Efforts the mapping page lists: the configured set, or all seven.
fn supported_efforts(thinking: &Thinking) -> Vec<Effort> {
    thinking
        .efforts
        .clone()
        .unwrap_or_else(|| Effort::ALL.to_vec())
}

fn effort_value_label(thinking: &Thinking, effort: Effort) -> String {
    thinking
        .mapping
        .get(&effort)
        .map(EffortValue::label)
        .unwrap_or_else(|| "Unsupported".to_owned())
}

fn effort_value_is_unsupported(thinking: &Thinking, effort: Effort) -> bool {
    matches!(
        thinking.mapping.get(&effort),
        None | Some(EffortValue::Unsupported)
    )
}

fn modality_label(modality: Modality) -> &'static str {
    match modality {
        Modality::Text => "Text",
        Modality::Image => "Image",
        Modality::Audio => "Audio",
        Modality::Video => "Video",
        Modality::File => "File",
    }
}

fn toml_scalar_label(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Which key/value editor a page is: custom headers or extra parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyRows {
    Headers,
    Params,
}

impl Wizard {
    /// Route one key press of the inline text editor.
    fn handle_model_edit(&mut self, key: Key, id: &str, model: &str) -> bool {
        if text_edit(&mut self.model.edit, key).is_some() {
            return true;
        }
        match key {
            Key::Enter => self.commit_model_edit(id, model),
            Key::Esc | Key::CtrlC => {
                self.model.editing = false;
                self.model.pending = None;
                self.set_status(None);
            }
            _ => {}
        }
        true
    }

    /// Commit the open inline editor, page by page.
    fn commit_model_edit(&mut self, id: &str, model: &str) {
        let text = self.model.edit.value().trim().to_owned();
        let page = self.current().clone();
        match page {
            Page::ModelDetail { .. } => {
                let Some(row) = self
                    .model
                    .detail
                    .selected_row()
                    .map(|row| row.label.clone())
                else {
                    self.model.editing = false;
                    return;
                };
                self.model.editing = false;
                let value = (!text.is_empty()).then_some(text);
                match row.as_str() {
                    "Display name" => {
                        self.edit_settings(id, model, "Display name saved", |settings| {
                            settings.display_name = value;
                        });
                    }
                    "Description" => {
                        self.edit_settings(id, model, "Description saved", |settings| {
                            settings.description = value;
                        });
                    }
                    _ => {}
                }
            }
            Page::ModelLimits { .. } => {
                let row = self.model.limits.selected;
                self.model.editing = false;
                match parse_token_count(&text) {
                    Err(error) => self.set_status(Some(error)),
                    Ok(value) => {
                        let message = LIMIT_MESSAGES[row.min(3)];
                        self.edit_settings(id, model, message, |settings| match row {
                            0 => settings.context_window = value,
                            1 => settings.max_input_tokens = value,
                            2 => settings.max_output_tokens = value,
                            _ => settings.default_output_tokens = value,
                        });
                    }
                }
            }
            Page::ModelThinking { .. } => {
                let row = self.model.thinking.selected;
                self.model.editing = false;
                if row == 4 {
                    if text.is_empty() {
                        self.set_status(Some(
                            "Enter a dotted path such as thinking.budget_tokens".to_owned(),
                        ));
                        return;
                    }
                    self.edit_settings(id, model, "Request format saved", |settings| {
                        settings
                            .thinking
                            .get_or_insert_with(Thinking::default)
                            .format = Some(RequestFormat::Custom(text.clone()));
                    });
                    return;
                }
                match parse_token_count(&text) {
                    Err(error) => self.set_status(Some(error)),
                    Ok(value) => {
                        self.edit_settings(id, model, "Thinking budget saved", |settings| {
                            settings
                                .thinking
                                .get_or_insert_with(Thinking::default)
                                .budget = Some(match value {
                                Some(tokens) => Budget::Fixed(tokens),
                                None => Budget::Auto,
                            });
                        })
                    }
                }
            }
            Page::ModelMapping { .. } => {
                let index = self.model.mapping.selected;
                self.model.editing = false;
                let thinking = self
                    .model_settings_of(id, model)
                    .thinking
                    .unwrap_or_default();
                let Some(effort) = supported_efforts(&thinking).get(index).copied() else {
                    return;
                };
                match parse_effort_value(&text) {
                    None => self.edit_settings(id, model, "Effort mapping cleared", |settings| {
                        if let Some(thinking) = settings.thinking.as_mut() {
                            thinking.mapping.remove(&effort);
                        }
                    }),
                    Some(value) => {
                        self.edit_settings(id, model, "Effort mapping saved", |settings| {
                            settings
                                .thinking
                                .get_or_insert_with(Thinking::default)
                                .mapping
                                .insert(effort, value);
                        });
                    }
                }
            }
            Page::ModelPricing { .. } => {
                let row = self.model.pricing.selected;
                self.model.editing = false;
                match parse_price(&text) {
                    Err(error) => self.set_status(Some(error)),
                    Ok(value) => self.edit_settings(id, model, "Price saved", |settings| {
                        let pricing = settings.pricing.get_or_insert_with(Pricing::default);
                        match row {
                            0 => pricing.input_per_million = value,
                            1 => pricing.output_per_million = value,
                            2 => pricing.cache_read_per_million = value,
                            _ => pricing.cache_write_per_million = value,
                        }
                    }),
                }
            }
            Page::ModelAdvanced { .. } => {
                let row = self.model.advanced.selected;
                self.model.editing = false;
                match row {
                    0 => match parse_sampling(&text, 2.0, "Temperature") {
                        Err(error) => self.set_status(Some(error)),
                        Ok(value) => {
                            self.edit_settings(id, model, "Temperature saved", |settings| {
                                settings
                                    .advanced
                                    .get_or_insert_with(Advanced::default)
                                    .temperature = value;
                            })
                        }
                    },
                    1 => match parse_sampling(&text, 1.0, "Top P") {
                        Err(error) => self.set_status(Some(error)),
                        Ok(value) => self.edit_settings(id, model, "Top P saved", |settings| {
                            settings
                                .advanced
                                .get_or_insert_with(Advanced::default)
                                .top_p = value;
                        }),
                    },
                    2 => match parse_count(&text, "Max retries") {
                        Err(error) => self.set_status(Some(error)),
                        Ok(value) => {
                            self.edit_settings(id, model, "Max retries saved", |settings| {
                                settings
                                    .advanced
                                    .get_or_insert_with(Advanced::default)
                                    .max_retries =
                                    value.and_then(|value| u32::try_from(value).ok());
                            })
                        }
                    },
                    _ => match parse_count(&text, "Request timeout") {
                        Err(error) => self.set_status(Some(error)),
                        Ok(value) => {
                            self.edit_settings(id, model, "Request timeout saved", |settings| {
                                settings
                                    .advanced
                                    .get_or_insert_with(Advanced::default)
                                    .request_timeout_secs = value;
                            })
                        }
                    },
                }
            }
            Page::ModelHeaders { .. } | Page::ModelParams { .. } => {
                let params = matches!(page, Page::ModelParams { .. });
                match self.model.pending.clone() {
                    None => {
                        if text.is_empty() {
                            self.model.editing = false;
                            let message = if params {
                                "Parameter name is required"
                            } else {
                                "Header name is required"
                            };
                            self.set_status(Some(message.to_owned()));
                            return;
                        }
                        // The key is known: clear the field for the value.
                        self.model.pending = Some(text);
                        self.model.edit.clear();
                        self.set_status(None);
                    }
                    Some(name) => {
                        self.model.editing = false;
                        self.model.pending = None;
                        let message = if params {
                            "Parameter saved"
                        } else {
                            "Header saved"
                        };
                        let params_value = parse_toml_scalar(&text);
                        self.edit_settings(id, model, message, move |settings| {
                            let advanced = settings.advanced.get_or_insert_with(Advanced::default);
                            if params {
                                advanced.extra_params.insert(name, params_value);
                            } else {
                                advanced.headers.insert(name, text);
                            }
                        });
                    }
                }
            }
            _ => {
                self.model.editing = false;
            }
        }
    }
}

/// Token count entry: `128k`, `1.5k`, `1m`, `1,048,576` or plain digits. An
/// empty string clears the value.
fn parse_token_count(text: &str) -> Result<Option<NonZeroU64>, String> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|character| !character.is_whitespace() && *character != ',' && *character != '_')
        .collect();
    if cleaned.is_empty() {
        return Ok(None);
    }
    let (digits, factor) = match cleaned.chars().last() {
        // Binary units: `128k` is 131072 tokens and `1m` is 1048576.
        Some('k' | 'K') => (&cleaned[..cleaned.len() - 1], 1024_f64),
        Some('m' | 'M') => (&cleaned[..cleaned.len() - 1], 1_048_576_f64),
        _ => (cleaned.as_str(), 1.0),
    };
    let invalid = || "Enter a number of tokens such as 128k or 200000".to_owned();
    let positive = || "Tokens must be greater than zero".to_owned();
    if digits.is_empty() || digits == "0" {
        return Err(positive());
    }
    if digits.contains('.') {
        if factor == 1.0 {
            return Err(invalid());
        }
        let value: f64 = digits.parse().map_err(|_| invalid())?;
        if !value.is_finite() || value <= 0.0 {
            return Err(positive());
        }
        let scaled = (value * factor).round();
        if scaled < 1.0 || scaled > u64::MAX as f64 {
            return Err("That token count is too large".to_owned());
        }
        return NonZeroU64::new(scaled as u64)
            .map(Some)
            .ok_or_else(positive);
    }
    if !digits.chars().all(|character| character.is_ascii_digit()) {
        return Err(invalid());
    }
    let value: u64 = digits.parse().map_err(|_| invalid())?;
    let scaled = value
        .checked_mul(factor as u64)
        .ok_or_else(|| "That token count is too large".to_owned())?;
    NonZeroU64::new(scaled).map(Some).ok_or_else(positive)
}

/// Price entry: `2`, `0.5`, `$2.00`. An empty string clears the value.
fn parse_price(text: &str) -> Result<Option<f64>, String> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|character| *character != '$' && *character != ',' && !character.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(None);
    }
    match cleaned.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0.0 => Ok(Some(value)),
        Ok(_) => Err("The price must be zero or more".to_owned()),
        Err(_) => Err("Enter a price such as 2 or 0.5".to_owned()),
    }
}

/// Sampling entry (`Temperature`, `Top P`) with an inclusive upper bound.
fn parse_sampling(text: &str, upper: f32, label: &str) -> Result<Option<f32>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<f32>() {
        Ok(value) if value.is_finite() && (0.0..=upper).contains(&value) => Ok(Some(value)),
        Ok(_) => Err(format!("{label} must be between 0 and {upper}")),
        Err(_) => Err(format!("{label} must be a number between 0 and {upper}")),
    }
}

/// Whole-number entry (`Max retries`, `Request timeout`).
fn parse_count(text: &str, label: &str) -> Result<Option<u64>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u64>()
        .map(Some)
        .map_err(|_| format!("{label} must be a whole number"))
}

/// Value editor of the effort mapping page; `None` clears the entry.
fn parse_effort_value(text: &str) -> Option<EffortValue> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    Some(match lower.as_str() {
        "unsupported" => EffortValue::Unsupported,
        "omit" => EffortValue::Omit,
        "true" => EffortValue::Bool(true),
        "false" => EffortValue::Bool(false),
        _ => match trimmed.parse::<u64>() {
            Ok(tokens) if trimmed.chars().all(|character| character.is_ascii_digit()) => {
                EffortValue::Tokens(tokens)
            }
            _ => EffortValue::String(trimmed.to_owned()),
        },
    })
}

/// Extra-parameter value: a TOML scalar when it parses as one, else a string.
fn parse_toml_scalar(text: &str) -> toml::Value {
    let trimmed = text.trim();
    let document = format!("value = {trimmed}");
    if let Ok(table) = toml::from_str::<toml::Table>(&document)
        && let Some(value) = table.get("value").cloned()
        && matches!(
            value,
            toml::Value::Integer(_) | toml::Value::Float(_) | toml::Value::Boolean(_)
        )
    {
        return value;
    }
    toml::Value::String(trimmed.to_owned())
}

/// `Auto -> Enabled -> Disabled -> Auto`.
fn cycle_tristate(value: Option<Tristate>) -> Option<Tristate> {
    match value {
        None | Some(Tristate::Auto) => Some(Tristate::Enabled),
        Some(Tristate::Enabled) => Some(Tristate::Disabled),
        Some(Tristate::Disabled) => Some(Tristate::Auto),
    }
}

/// Lowest free copy id for `model`: `-copy`, `-copy-2`, `-copy-3`, …
fn unique_model_id(models: &[String], model: &str) -> String {
    let base = format!("{model}-copy");
    if !models.iter().any(|candidate| candidate == &base) {
        return base;
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{model}-copy-{suffix}");
        if !models.iter().any(|existing| existing == &candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Which input `Ctrl+C` should clear first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClearTarget {
    Name,
    BaseUrl,
    Key,
    Env,
    Manual,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::{Path, PathBuf};

    const KEY: &str = "sk-test-123";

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

    fn frame(wizard: &Wizard, width: usize) -> String {
        plain(&wizard.lines(width).concat())
    }

    fn feed(wizard: &mut Wizard, bytes: &[u8]) {
        assert!(wizard.input(bytes), "wizard must stay open for {bytes:?}");
    }

    fn config_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("config.toml")
    }

    fn start(path: &Path) -> Wizard {
        Wizard::new(Config::default(), path.to_path_buf())
    }

    /// Root `Providers` -> `Add` -> protocol page.
    fn open_add(wizard: &mut Wizard) {
        feed(wizard, b"\r");
    }

    /// Protocol page -> name page.
    fn open_name(wizard: &mut Wizard) {
        feed(wizard, b"\r");
    }

    /// Walk the flow up to the models page with the given field values.
    fn reach_models(wizard: &mut Wizard, name: &str, url: &str, key: &str) {
        open_add(wizard);
        open_name(wizard);
        feed(wizard, name.as_bytes());
        feed(wizard, b"\r");
        feed(wizard, url.as_bytes());
        feed(wizard, b"\r");
        feed(wizard, b"\r"); // API key
        feed(wizard, key.as_bytes());
        feed(wizard, b"\r");
    }

    #[test]
    fn protocol_page_matches_the_sample_frame() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        open_add(&mut wizard);
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        assert_eq!(wizard.hints(), "↑↓ select    enter continue    esc back");
        let lines: Vec<String> = wizard.lines(80).into_iter().map(|l| plain(&l)).collect();
        assert_eq!(lines[0].trim_end(), "  Providers / Add");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2].trim_end(), "  Select API protocol");
        assert_eq!(lines[3], "");
        assert_eq!(lines[4].trim_end(), "  › OpenAI Chat Completions");
        assert_eq!(lines[5].trim_end(), "    OpenAI Responses API");
        assert_eq!(lines[6], "");
        assert_eq!(
            lines[7].trim_end(),
            "  ↑↓ select    enter continue    esc back"
        );
        // Breadcrumb + step counter are right aligned on the step pages.
        open_name(&mut wizard);
        let header = plain(&wizard.lines(80)[0]);
        assert!(header.starts_with("  Providers / Add"), "{header:?}");
        assert!(header.ends_with("2/6"), "{header:?}");
        assert_eq!(header.chars().count(), 80);
    }

    #[test]
    fn happy_path_saves_toml_and_applies_the_default_model_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = start(&path);

        open_add(&mut wizard);
        open_name(&mut wizard);
        feed(&mut wizard, b"OpenRouter");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"https://openrouter.ai/api/v1");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\r"); // API key
        feed(&mut wizard, KEY.as_bytes());
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x1b[B"); // Add manually
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"openai/gpt-4.1, openai/o3");
        feed(&mut wizard, b"\r"); // add the ids
        feed(&mut wizard, b"\r"); // continue to review
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        let review = frame(&wizard, 80);
        assert!(review.contains("6/6"), "{review:?}");
        assert!(review.contains("OpenRouter"), "{review:?}");
        assert!(review.contains("OpenAI Chat Completions"), "{review:?}");
        assert!(
            review.contains("https://openrouter.ai/api/v1"),
            "{review:?}"
        );
        assert!(review.contains("API key"), "{review:?}");
        assert!(review.contains("Configured"), "{review:?}");
        assert!(review.contains("Save provider"), "{review:?}");
        assert!(review.contains("Edit configuration"), "{review:?}");
        assert!(review.contains("Discard"), "{review:?}");
        assert!(!path.exists(), "nothing is written before Save provider");

        assert!(!wizard.input(b"\r"), "saving closes the wizard");
        assert!(path.exists(), "Save provider writes the config");

        let saved = wizard.take_saved().expect("saved config");
        assert_eq!(saved.default_model, "openrouter/openai/gpt-4.1");
        let provider = &saved.providers["openrouter"];
        assert_eq!(provider.name.as_deref(), Some("OpenRouter"));
        assert_eq!(provider.api, Api::ChatCompletions);
        assert_eq!(provider.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(provider.models, ["openai/gpt-4.1", "openai/o3"]);
        assert_eq!(provider.api_key.as_deref(), Some(KEY));

        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded, saved);
        assert_eq!(reloaded.default_model, "openrouter/openai/gpt-4.1");
    }

    #[test]
    fn responses_protocol_is_parsed_through_from_str() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = start(&path);
        open_add(&mut wizard);
        feed(&mut wizard, b"\x1b[B"); // OpenAI Responses API
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("2/6"));
        feed(&mut wizard, b"Local");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"http://localhost:1234");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x1b[B"); // Environment variable
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"LOCAL_KEY");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Skip for now
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("Environment variable"));
        assert!(!wizard.input(b"\r"), "Save provider closes the wizard");
        let saved = wizard.take_saved().expect("saved config");
        let provider = &saved.providers["local"];
        assert_eq!(provider.api, Api::Responses);
        assert_eq!(provider.api_key_env.as_deref(), Some("LOCAL_KEY"));
        assert_eq!(provider.api_key, None);
        assert!(provider.models.is_empty());
        assert_eq!(
            saved.default_model, "",
            "no models, default_model untouched"
        );
    }

    #[test]
    fn skipped_models_save_and_leave_the_default_model_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut config = Config {
            default_model: "local/m".to_owned(),
            ..Config::default()
        };
        config.providers.insert(
            "local".to_owned(),
            Provider {
                name: Some("Local".to_owned()),
                api: Api::ChatCompletions,
                base_url: "http://localhost:1234".to_owned(),
                api_key: None,
                api_key_env: None,
                models: vec!["m".to_owned()],
                headers: BTreeMap::new(),
                settings: BTreeMap::new(),
            },
        );
        let mut wizard = Wizard::new(config, path.clone());

        reach_models(&mut wizard, "Empty", "https://empty.example", KEY);
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Skip for now
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("Models"));
        assert!(!wizard.input(b"\r"), "an empty provider still saves");

        let saved = wizard.take_saved().expect("saved config");
        assert_eq!(saved.default_model, "local/m");
        assert_eq!(saved.providers["empty"].models, Vec::<String>::new());
        assert_eq!(saved.providers.len(), 2);
        verify_reload(&path, &saved);
    }

    fn verify_reload(path: &Path, saved: &Config) {
        let reloaded = Config::load(path).unwrap().expect("config on disk");
        assert_eq!(&reloaded, saved);
    }

    #[test]
    fn invalid_base_url_is_rejected_without_writing() {
        for url in ["ftp://x", "not a url"] {
            let dir = tempfile::tempdir().unwrap();
            let path = config_path(&dir);
            let mut wizard = start(&path);
            reach_models(&mut wizard, "Bad", url, KEY);
            feed(&mut wizard, b"\x1b[B\x1b[B"); // Skip for now
            feed(&mut wizard, b"\r");
            assert!(wizard.input(b"\r"), "the wizard stays open on error");
            assert!(!wizard.status().unwrap_or_default().is_empty());
            assert!(!path.exists(), "invalid input never writes {url:?}");
            assert!(wizard.take_saved().is_none());
        }
    }

    #[test]
    fn empty_name_is_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = start(&path);
        reach_models(&mut wizard, "   ", "https://example.com/v1", KEY);
        feed(&mut wizard, b"\x1b[B\x1b[B");
        feed(&mut wizard, b"\r");
        assert!(wizard.input(b"\r"));
        assert!(!wizard.status().unwrap_or_default().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn esc_restores_text_and_review_edits_return_to_the_name_page() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        open_add(&mut wizard);
        open_name(&mut wizard);
        feed(&mut wizard, b"Acme");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"https://acme.example/v1");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\r"); // API key
        feed(&mut wizard, KEY.as_bytes());
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x1b[B"); // Add manually
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"acme/one");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\r"); // review

        // Edit configuration returns to the name page with everything intact.
        feed(&mut wizard, b"\x1b[B");
        feed(&mut wizard, b"\r");
        let name_page = frame(&wizard, 80);
        assert!(name_page.contains("2/6"), "{name_page:?}");
        assert!(name_page.contains("Acme"), "{name_page:?}");
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("https://acme.example/v1"));
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\r"); // into the key page again
        feed(&mut wizard, b"\r"); // masked key is retained
        feed(&mut wizard, b"\x1b[H"); // first action
        feed(&mut wizard, b"\x1b[B"); // Add manually
        feed(&mut wizard, b"\r"); // manual page keeps the typed model list
        let manual = frame(&wizard, 80);
        assert!(
            manual.contains("acme/one"),
            "models are retained: {manual:?}"
        );

        // Esc walks back a page at a time and each page keeps its text.
        feed(&mut wizard, b"\x1b"); // manual -> models
        let models = frame(&wizard, 80);
        assert!(models.contains("acme/one"), "model row listed: {models:?}");
        feed(&mut wizard, b"\x1b"); // key page
        feed(&mut wizard, b"\x1b"); // auth
        feed(&mut wizard, b"\x1b"); // base url
        assert!(frame(&wizard, 80).contains("https://acme.example/v1"));
        feed(&mut wizard, b"\x1b"); // name
        assert!(frame(&wizard, 80).contains("Acme"));
    }

    #[test]
    fn unsaved_changes_confirm_defaults_to_cancel_and_keeps_the_wizard_open() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        open_add(&mut wizard);
        open_name(&mut wizard);
        feed(&mut wizard, b"Acme");
        feed(&mut wizard, b"\x1b"); // back to the protocol page
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        feed(&mut wizard, b"\x1b"); // leaves the flow: confirm first
        let confirm = frame(&wizard, 80);
        assert!(confirm.contains("Discard unsaved changes?"), "{confirm:?}");
        assert!(confirm.contains("› Cancel"), "{confirm:?}");
        assert!(confirm.contains("Discard"), "{confirm:?}");
        assert_eq!(wizard.hints(), "enter confirm    esc back");
        feed(&mut wizard, b"\r"); // Cancel (the default) keeps the wizard open
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        assert!(frame(&wizard, 80).contains("Select API protocol"));
        // The draft survived the detour.
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("Acme"));
    }

    #[test]
    fn untouched_flow_leaves_without_a_confirmation() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        open_add(&mut wizard);
        assert!(wizard.input(b"\x1b"), "esc returns to the root menu");
        assert_eq!(wizard.breadcrumb(), "Providers");
        assert!(wizard.input(b"\r"), "re-entering the flow is allowed");
        assert!(!wizard.input(b"\x03"), "ctrl+c aborts a clean flow");
        assert_eq!(wizard.take_saved().map(|_| ()), None);
    }

    #[test]
    fn ctrl_c_clears_a_text_input_before_leaving() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        open_add(&mut wizard);
        open_name(&mut wizard);
        feed(&mut wizard, b"Acme");
        feed(&mut wizard, b"\x03");
        let page = frame(&wizard, 80);
        assert!(!page.contains("Acme"), "ctrl+c clears the field: {page:?}");
        assert_eq!(wizard.breadcrumb(), "Providers / Add", "still in the flow");
        // Empty again: ctrl+c behaves like esc and pops the page.
        feed(&mut wizard, b"\x03");
        assert!(frame(&wizard, 80).contains("Select API protocol"));
    }

    #[test]
    fn api_key_never_leaks_into_frames_hints_status_or_debug() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_models(
            &mut wizard,
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            KEY,
        );
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Skip for now
        feed(&mut wizard, b"\r");
        assert!(frame(&wizard, 80).contains("Configured"));

        let mut pages = vec![wizard.lines(80)];
        assert!(!wizard.hints().contains(KEY));
        assert!(!wizard.status().unwrap_or_default().contains(KEY));
        assert!(!format!("{wizard:?}").contains(KEY));
        assert!(!wizard.breadcrumb().contains(KEY));
        // Walk the whole flow once more and check every frame on the way.
        feed(&mut wizard, b"\x1b[B"); // Edit configuration
        feed(&mut wizard, b"\r");
        for bytes in [
            &b"\r"[..],
            &b"\r"[..],
            &b"\r"[..],
            &b"\x1b"[..],
            &b"\x1b"[..],
            &b"\x1b"[..],
        ] {
            feed(&mut wizard, bytes);
            pages.push(wizard.lines(80));
        }
        for lines in pages {
            let text = plain(&lines.concat());
            assert!(!text.contains(KEY), "leaked in frame: {text:?}");
            assert!(!text.contains("sk-"), "leaked in frame: {text:?}");
        }
    }

    #[test]
    fn provider_ids_are_slugged_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = start(&path);
        reach_models(
            &mut wizard,
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            KEY,
        );
        feed(&mut wizard, b"\x1b[B\x1b[B");
        feed(&mut wizard, b"\r");
        assert!(!wizard.input(b"\r"), "first save closes the wizard");
        let first = wizard.take_saved().expect("first save");
        assert!(first.providers.contains_key("openrouter"));

        let mut second = Wizard::new(first, path.clone());
        reach_models(
            &mut second,
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            KEY,
        );
        feed(&mut second, b"\x1b[B\x1b[B");
        feed(&mut second, b"\r");
        assert!(!second.input(b"\r"));
        let config = second.take_saved().expect("second save");
        assert!(config.providers.contains_key("openrouter"));
        assert!(config.providers.contains_key("openrouter-2"));
        assert_eq!(
            config.providers["openrouter-2"].name.as_deref(),
            Some("OpenRouter")
        );
    }

    #[test]
    fn frames_are_deterministic_across_every_add_page() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        let mut frames = Vec::new();
        for bytes in [
            &b"\r"[..],    // protocol
            &b"\r"[..],    // name
            &b"Local"[..], // typing
            &b"\r"[..],    // base url
            &b"http://localhost:1"[..],
            &b"\r"[..],     // auth
            &b"\x1b[B"[..], // none
            &b"\r"[..],     // models
            &b"\r"[..],     // fetch placeholder
            &b"\x1b"[..],
            &b"\x1b[B\x1b[B"[..], // skip
        ] {
            feed(&mut wizard, bytes);
            let first = wizard.lines(80);
            let second = wizard.lines(80);
            assert_eq!(first, second, "lines are deterministic");
            for line in &first {
                assert!(!line.contains("\x1b[48;"), "no background: {line:?}");
                assert!(!line.contains("\x1b[K"), "renderer owns erase: {line:?}");
                assert!(
                    !line.contains('\x1b') || line.ends_with(super::super::RESET),
                    "coloured line ends with reset: {line:?}"
                );
                assert!(crate::wizard::components::width_of(&plain(line)) <= 80);
            }
            frames.push(first);
        }
        assert!(frames.len() > 5);
        assert!(wizard.desired_height() > 0);
    }
    // -- async model fetch ------------------------------------------------

    /// One captured request of the mock server.
    #[derive(Debug)]
    struct Captured {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
    }

    struct Mock {
        url: String,
        requests: std::sync::mpsc::Receiver<Captured>,
    }

    /// Serve `responses` in order on an ephemeral port, capturing each request.
    fn mock(responses: Vec<(u16, String)>) -> Mock {
        use tiny_http::{Response, Server};
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let (tx, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) else {
                    return;
                };
                let captured = Captured {
                    method: request.method().as_str().to_owned(),
                    url: request.url().to_owned(),
                    headers: request
                        .headers()
                        .iter()
                        .map(|header| {
                            (
                                header.field.as_str().to_string().to_ascii_lowercase(),
                                header.value.as_str().to_owned(),
                            )
                        })
                        .collect(),
                };
                let _ = tx.send(captured);
                let _ = request.respond(Response::from_string(body).with_status_code(status));
            }
        });
        Mock { url, requests }
    }

    /// Serve a single reply after `delay`, so `esc` can be tested mid-flight.
    fn mock_delayed(delay: Duration, body: &'static str) -> String {
        use tiny_http::{Response, Server};
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            if let Ok(Some(request)) = server.recv_timeout(Duration::from_secs(10)) {
                std::thread::sleep(delay);
                let _ = request.respond(Response::from_string(body));
            }
        });
        url
    }

    /// Walk to the model-fetch page of the add flow.
    fn reach_fetch(wizard: &mut Wizard, url: &str) {
        reach_models(wizard, "Local", url, KEY);
        feed(wizard, b"\r"); // Fetch available models
        assert_eq!(wizard.breadcrumb(), "Providers / Add / Models");
    }

    /// Poll until `done`, giving the worker up to ~5 s.
    fn wait(wizard: &mut Wizard, done: impl Fn(&Wizard) -> bool) {
        for _ in 0..1_000 {
            if done(wizard) {
                return;
            }
            wizard.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for the model fetch to settle");
    }

    fn fetch_frame(wizard: &Wizard) -> String {
        plain(&wizard.lines(80).concat())
    }

    const MODELS: &str = r#"{"data":[{"id":"openai/gpt-4.1","context_length":1047576},{"id":"local/small","context_length":200000}]}"#;

    #[test]
    fn fetch_success_renders_search_rows_context_and_footer() {
        let mock = mock(vec![(200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        let loading = fetch_frame(&wizard);
        assert!(
            loading.contains("Fetching available models…"),
            "{loading:?}"
        );
        assert_eq!(wizard.hints(), "esc cancel");
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });

        let request = mock
            .requests
            .recv_timeout(Duration::from_secs(5))
            .expect("the fetch reached the server");
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "/models");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "authorization" && value == &format!("Bearer {KEY}")),
            "bearer key sent: {:?}",
            request.headers
        );

        assert_eq!(wizard.hints(), "space toggle    enter add    esc back");
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("› Search models…"), "{frame:?}");
        assert!(frame.contains("› ○ openai/gpt-4.1"), "{frame:?}");
        assert!(frame.contains("○ local/small"), "{frame:?}");
        assert!(frame.contains("0 selected · 2 available"), "{frame:?}");
        let lines = wizard.lines(80);
        let first = plain(&lines[3]);
        let second = plain(&lines[4]);
        assert!(first.trim_end().ends_with("1M"), "{first:?}");
        assert!(second.trim_end().ends_with("200K"), "{second:?}");
        assert_eq!(crate::wizard::components::width_of(&first), 80);
        assert_eq!(crate::wizard::components::width_of(&second), 80);
        assert!(!frame.contains(KEY), "the key is never rendered");
    }

    #[test]
    fn space_toggles_enter_adds_and_esc_back_keeps_the_selection() {
        let mock = mock(vec![(200, MODELS.to_owned()), (200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });

        feed(&mut wizard, b" ");
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("◉ openai/gpt-4.1"), "{frame:?}");
        assert!(frame.contains("1 selected · 2 available"), "{frame:?}");
        // Tab toggles too, and Ctrl+A selects every filtered row.
        feed(&mut wizard, b"\x01");
        assert!(fetch_frame(&wizard).contains("2 selected · 2 available"));
        feed(&mut wizard, b"\t");
        assert!(fetch_frame(&wizard).contains("1 selected · 2 available"));

        // Esc goes back to the model choice and keeps the selection.
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        assert_eq!(wizard.add.fetch_models.selected_count(), 1);
        assert_eq!(wizard.add.model_ids, Vec::<String>::new());

        // Enter on "Fetch available models" restarts the fetch; a fresh list
        // marks nothing but keeps working, then Enter adds the selection.
        feed(&mut wizard, b"\r");
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });
        assert_eq!(
            wizard.add.fetch_models.selected_count(),
            0,
            "a fresh fetch starts unselected"
        );
        feed(&mut wizard, b" ");
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.add.model_ids, vec!["openai/gpt-4.1".to_owned()]);
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        let review = fetch_frame(&wizard);
        assert!(review.contains("6/6"), "{review:?}");
        assert!(review.contains("Save provider"), "{review:?}");
    }

    #[test]
    fn typing_filters_the_model_list() {
        let mock = mock(vec![(200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });

        feed(&mut wizard, b"local");
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("local/small"), "{frame:?}");
        assert!(!frame.contains("openai/gpt-4.1"), "{frame:?}");
        assert!(frame.contains("0 selected · 2 available"), "{frame:?}");
        // Space still toggles while the filter is active.
        feed(&mut wizard, b" ");
        assert!(frame.contains("○ local/small"));
        assert!(fetch_frame(&wizard).contains("1 selected · 2 available"));
        // Backspace widens the filter again.
        feed(&mut wizard, b"\x7f\x7f\x7f\x7f\x7f");
        assert!(fetch_frame(&wizard).contains("openai/gpt-4.1"));
    }

    #[test]
    fn unauthorized_status_shows_the_failure_page_actions() {
        let mock = mock(vec![(401, r#"{"error":{"message":"bad key"}}"#.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });

        let frame = fetch_frame(&wizard);
        assert!(frame.contains("Unable to fetch models"), "{frame:?}");
        assert!(frame.contains("401 Unauthorized"), "{frame:?}");
        assert!(!frame.contains(KEY), "the key never leaks: {frame:?}");
        for action in [
            "Retry",
            "Edit API key",
            "Edit base URL",
            "Add manually",
            "Skip for now",
        ] {
            assert!(frame.contains(action), "missing {action}: {frame:?}");
        }
        assert!(frame.contains("› Retry"), "Retry is first: {frame:?}");
        assert_eq!(wizard.hints(), "↑↓ select    enter confirm    esc back");
    }

    #[test]
    fn retry_reruns_the_fetch_and_can_succeed() {
        let mock = mock(vec![
            (401, r#"{"error":"nope"}"#.to_owned()),
            (200, MODELS.to_owned()),
        ]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        feed(&mut wizard, b"\r"); // Retry (default selection)
        assert!(matches!(wizard.add.fetch_state, FetchState::Loading));
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("openai/gpt-4.1"), "{frame:?}");
        assert!(!frame.contains("401"), "{frame:?}");
    }

    #[test]
    fn invalid_json_shows_the_failure_page_without_panicking() {
        let mock = mock(vec![(200, "definitely not json".to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("Unable to fetch models"), "{frame:?}");
        assert!(frame.contains("Retry"), "{frame:?}");
    }

    #[test]
    fn esc_while_loading_cancels_and_a_late_reply_is_ignored() {
        let url = mock_delayed(
            Duration::from_millis(250),
            r#"{"models":[{"id":"late/model"}]}"#,
        );
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &url);
        assert!(wizard.input(b"\x1b"), "cancel keeps the wizard open");
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        assert!(wizard.add.fetch_job.is_none());
        // The worker is still running; its reply must not touch the UI.
        std::thread::sleep(Duration::from_millis(400));
        for _ in 0..20 {
            wizard.poll();
        }
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        assert!(matches!(wizard.add.fetch_state, FetchState::Loading));
        assert!(wizard.add.fetch_models.is_empty());
        assert_eq!(wizard.add.model_ids, Vec::<String>::new());
    }

    #[test]
    fn spinner_is_a_pure_function_of_the_tick() {
        let mut wizard = start(Path::new("/tmp/config.toml"));
        // Reach the page without spawning a worker: only the render matters.
        wizard.push(Page::AddFetch);
        let first = fetch_frame(&wizard);
        assert!(
            first.contains(&format!(
                "{} Fetching available models…",
                spinner(wizard.tick)
            )),
            "{first:?}"
        );
        assert_eq!(first, fetch_frame(&wizard), "rendering is deterministic");
        let before = wizard.tick;
        for _ in 0..3 {
            wizard.poll();
        }
        assert_eq!(wizard.tick, before + 3);
        let next = fetch_frame(&wizard);
        assert!(
            next.contains(&format!(
                "{} Fetching available models…",
                spinner(before + 3)
            )),
            "{next:?}"
        );
        assert_ne!(first, next, "the spinner advances with the tick counter");
        assert_eq!(wizard.hints(), "esc cancel");
    }

    #[test]
    fn custom_headers_reach_the_model_request() {
        let mock = mock(vec![(200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_models(&mut wizard, "Local", &mock.url, KEY);
        wizard
            .add
            .headers
            .insert("X-Title".to_owned(), "Nexi Agent".to_owned());
        wizard
            .add
            .headers
            .insert("Authorization".to_owned(), "Bearer overridden".to_owned());
        feed(&mut wizard, b"\r");
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });
        let request = mock.requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(header("x-title").as_deref(), Some("Nexi Agent"));
        assert_eq!(header("authorization"), Some(format!("Bearer {KEY}")));
    }

    #[test]
    fn parse_models_accepts_data_models_and_bare_arrays() {
        let data = parse_models(&serde_json::json!({
            "data": [
                {"id": "a", "context_length": 1000},
                {"id": "b", "context_window": 2000},
                {"no-id": true},
                "c",
                7
            ]
        }));
        assert_eq!(
            data,
            vec![
                ModelEntry {
                    id: "a".to_owned(),
                    context: Some(1000)
                },
                ModelEntry {
                    id: "b".to_owned(),
                    context: Some(2000)
                },
                ModelEntry {
                    id: "c".to_owned(),
                    context: None
                },
            ]
        );
        assert_eq!(
            parse_models(&serde_json::json!({"models": [{"id": "m"}]})),
            vec![ModelEntry {
                id: "m".to_owned(),
                context: None
            }]
        );
        assert_eq!(
            parse_models(&serde_json::json!(["x", "y"])),
            vec![
                ModelEntry {
                    id: "x".to_owned(),
                    context: None
                },
                ModelEntry {
                    id: "y".to_owned(),
                    context: None
                },
            ]
        );
        assert!(parse_models(&serde_json::json!({"unexpected": []})).is_empty());
    }

    #[test]
    fn already_added_models_are_marked_registered() {
        let mock = mock(vec![(200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_models(&mut wizard, "Local", &mock.url, KEY);
        // Add one id by hand that the server will also report.
        feed(&mut wizard, b"\x1b[B"); // Add manually
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"openai/gpt-4.1");
        feed(&mut wizard, b"\r"); // add the id
        feed(&mut wizard, b"\r"); // empty entry -> review
        feed(&mut wizard, b"\x1b"); // review -> manual page
        feed(&mut wizard, b"\x1b"); // manual page -> models
        feed(&mut wizard, b"\x1b[H"); // first action: fetch
        feed(&mut wizard, b"\r");
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });
        let frame = fetch_frame(&wizard);
        assert!(frame.contains("openai/gpt-4.1"), "{frame:?}");
        assert!(frame.contains("1M · registered"), "{frame:?}");
        assert!(!frame.contains("200K · registered"), "{frame:?}");
    }
    #[test]
    fn failure_actions_jump_to_the_matching_pages() {
        let server = mock(vec![
            (401, "denied".to_owned()),
            (401, "denied".to_owned()),
            (401, "denied".to_owned()),
        ]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &server.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        // Edit API key (second action).
        feed(&mut wizard, b"\x1b[B");
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Add");
        let key_page = fetch_frame(&wizard);
        assert!(key_page.contains("4/6"), "{key_page:?}");
        assert!(key_page.contains("API key"), "{key_page:?}");

        // Add manually (fourth action).
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &server.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        feed(&mut wizard, b"\x1b[B\x1b[B\x1b[B");
        feed(&mut wizard, b"\r");
        assert!(fetch_frame(&wizard).contains("Add models manually"));

        // Skip for now (fifth action) goes straight to the review.
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &server.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        feed(&mut wizard, b"\x1b[B\x1b[B\x1b[B\x1b[B");
        feed(&mut wizard, b"\r");
        assert!(fetch_frame(&wizard).contains("6/6"));
        assert!(fetch_frame(&wizard).contains("Save provider"));

        // Edit base URL (third action) returns to the URL page.
        let mut wizard = start(Path::new("/tmp/config.toml"));
        let last = mock(vec![(401, "denied".to_owned())]);
        reach_fetch(&mut wizard, &last.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Failed(_))
        });
        feed(&mut wizard, b"\x1b[B\x1b[B");
        feed(&mut wizard, b"\r");
        let url_page = fetch_frame(&wizard);
        assert!(url_page.contains("3/6"), "{url_page:?}");
        assert!(url_page.contains("Base URL"), "{url_page:?}");
    }

    // -- manage / detail ---------------------------------------------------

    /// Provider with the given display name, models, optional inline key and
    /// `headers` custom header rows.
    fn seeded(display: &str, models: &[&str], key: Option<&str>, headers: usize) -> Provider {
        Provider {
            name: Some(display.to_owned()),
            api: Api::ChatCompletions,
            base_url: "https://example.com/v1".to_owned(),
            api_key: key.map(str::to_owned),
            api_key_env: None,
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            headers: (0..headers)
                .map(|index| (format!("X-{index}"), "v".to_owned()))
                .collect(),
            settings: BTreeMap::new(),
        }
    }

    fn seeded_config(path: &Path, providers: Vec<(&str, Provider)>) -> Config {
        let mut config = Config::default();
        for (id, provider) in providers {
            config.providers.insert(id.to_owned(), provider);
        }
        config.save(path).unwrap();
        config
    }

    /// Root `Providers` -> `Manage`.
    fn open_manage(wizard: &mut Wizard) {
        feed(wizard, b"\x1b[B");
        feed(wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
    }

    /// Root -> Manage -> the provider row at `index`.
    fn open_detail(wizard: &mut Wizard, index: usize) {
        open_manage(wizard);
        for _ in 0..index {
            feed(wizard, b"\x1b[B");
        }
        feed(wizard, b"\r");
    }

    /// The muted value column is assembled from display widths, so no width,
    /// note length or multi-byte content can panic or overflow the row.
    #[test]
    fn muted_row_notes_never_panic_and_stay_inside_the_width() {
        for (label, note) in [
            ("Àcme 界 ›", "Unsupported ●•"),
            ("›", "x"),
            ("a", "Unsupported Unsupported Unsupported"),
            ("••••••••", "界界界界界界界界界界"),
            ("", ""),
            ("e\u{301}e\u{301}", "Unsupported"),
        ] {
            for muted in [false, true] {
                for width in 1..=40 {
                    let view = RowView {
                        marker: true,
                        checkbox: Some(true),
                        label: label.to_owned(),
                        note: note.to_owned(),
                    };
                    let line = row_line_note(&view, width, muted);
                    let readable = plain(&line);
                    assert!(
                        crate::wizard::components::width_of(&readable) <= width,
                        "{label:?}/{note:?} muted={muted} width={width} -> {readable:?}"
                    );
                    assert!(!readable.contains('\n'), "{readable:?}");
                }
            }
        }
    }

    /// Every B2 page renders inside any terminal width without panicking, and no
    /// rendered line exceeds the requested width (AGENTS.md resize rule).
    #[test]
    fn every_model_page_renders_at_any_width() {
        // Row indices into the model detail (…, 5 Token limits … 13 Delete) and
        // into the Thinking (2/3) and Advanced (4/5/6) pages.
        let cases: [(&[usize], &str); 13] = [
            (&[], "Providers / Àcme ψ / m1"),
            (&[5], " / Token limits"),
            (&[6], " / Thinking"),
            (&[6, 2], " / Thinking / Efforts"),
            (&[6, 3], " / Thinking / Mapping"),
            (&[7], " / Modalities"),
            (&[8], " / Capabilities"),
            (&[9], " / Pricing"),
            (&[10], " / Advanced"),
            (&[10, 4], " / Advanced / Headers"),
            (&[10, 5], " / Advanced / Parameters"),
            (&[10, 6], " / Advanced / Compatibility"),
            (&[13], " / Delete"),
        ];
        for (path, expected) in cases {
            for width in [1usize, 5, 12, 15, 20, 40, 80] {
                let dir = tempfile::tempdir().unwrap();
                let config_path = config_path(&dir);
                let config = seeded_config(
                    &config_path,
                    vec![("acme", seeded("Àcme ψ", &["m1", "m2"], None, 2))],
                );
                let mut wizard = Wizard::new(config, config_path);
                open_detail(&mut wizard, 0);
                enter_detail_row(&mut wizard, 5);
                feed(&mut wizard, b"\r");
                assert_eq!(wizard.breadcrumb(), "Providers / Àcme ψ / m1");
                for index in path {
                    enter_detail_row(&mut wizard, *index);
                }
                assert!(
                    wizard.breadcrumb().ends_with(expected),
                    "unexpected page {:?} (wanted suffix {expected:?})",
                    wizard.breadcrumb()
                );

                let lines = wizard.lines(width);
                assert!(
                    !lines.is_empty(),
                    "{:?} rendered nothing at width {width}",
                    wizard.breadcrumb()
                );
                for line in &lines {
                    assert!(
                        !line.contains('\n') && !line.contains('\r'),
                        "raw newline in {line:?}"
                    );
                    let readable = plain(line);
                    assert!(
                        crate::wizard::components::width_of(&readable) <= width,
                        "{:?} at width {width} rendered {readable:?}",
                        wizard.breadcrumb()
                    );
                }
                // The same page must survive its own scroll windows.
                for rows in [3usize, 6, 12, 40] {
                    wizard.set_rows(rows);
                    let _ = wizard.lines(width);
                }
                wizard.set_rows(200);
            }
        }
    }

    #[test]
    fn manage_list_orders_by_display_name_and_aligns_model_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        // The map keys sort in the opposite order of the display names.
        let config = seeded_config(
            &path,
            vec![
                ("a-key", seeded("Zulu", &["a", "b", "c"], None, 0)),
                ("z-key", seeded("Alpha", &["a"], None, 0)),
                ("m-key", seeded("Mike", &[], None, 0)),
            ],
        );
        let mut wizard = Wizard::new(config, path);
        open_manage(&mut wizard);
        assert_eq!(wizard.hints(), "↑↓ select    enter open    esc back");
        let lines = wizard.lines(80);
        assert_eq!(plain(&lines[2]).trim_end(), "  › Search providers…");
        assert_eq!(plain(&lines[3]), "", "blank row after the search row");
        assert!(plain(&lines[4]).contains("Alpha"), "{:?}", plain(&lines[4]));
        assert!(plain(&lines[5]).contains("Mike"));
        assert!(plain(&lines[6]).contains("Zulu"));
        let first = plain(&lines[4]);
        assert!(first.trim_end().ends_with("1 models"), "{first:?}");
        assert_eq!(crate::wizard::components::width_of(&first), 80);
        assert!(plain(&lines[6]).trim_end().ends_with("3 models"));

        // Clicking the second provider row selects it (row 6, 1-based: the
        // search row and its blank line take rows 3 and 4).
        feed(&mut wizard, b"\x1b[<0;5;6M");
        assert_eq!(wizard.manage.list.selected, 1);
        assert!(frame(&wizard, 80).contains("› Mike"));

        // Typing a query with no match shows the muted note.
        feed(&mut wizard, b"zzz");
        let empty = frame(&wizard, 80);
        assert!(empty.contains("No providers match"), "{empty:?}");
        assert!(!empty.contains("Alpha"), "{empty:?}");
    }

    #[test]
    fn search_filtering_narrows_rows_and_keeps_the_selection_valid() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![
                ("alpha", seeded("Alpha", &["a"], None, 0)),
                ("beta", seeded("Beta", &["b"], None, 0)),
                ("gamma", seeded("Gamma", &["c"], None, 0)),
            ],
        );
        let mut wizard = Wizard::new(config, path);
        open_manage(&mut wizard);
        feed(&mut wizard, b"\x1b[B\x1b[B");
        assert_eq!(wizard.manage.list.selected, 2, "Gamma is selected");

        feed(&mut wizard, b"al");
        assert_eq!(wizard.manage.ids.len(), 1);
        assert_eq!(wizard.manage.list.selected, 0, "selection is clamped");
        let filtered = frame(&wizard, 80);
        assert!(filtered.contains("Alpha"), "{filtered:?}");
        assert!(!filtered.contains("Beta"), "{filtered:?}");
        assert!(!filtered.contains("Gamma"), "{filtered:?}");

        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Alpha");
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
        assert_eq!(wizard.manage.list.selected, 0, "selection is kept");
    }

    #[test]
    fn detail_renders_inline_values_and_the_command_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![(
                "openrouter",
                seeded("OpenRouter", &["m1", "m2", "m3"], Some(KEY), 2),
            )],
        );
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter");
        assert_eq!(wizard.hints(), "↑↓ select    enter edit    esc back");
        let text = frame(&wizard, 80);
        for label in [
            "Name",
            "Protocol",
            "Base URL",
            "Authentication",
            "Headers",
            "Models",
            "Test connection",
            "Duplicate provider",
            "Delete provider",
        ] {
            assert!(text.contains(label), "missing {label}: {text:?}");
        }
        assert!(text.contains("OpenRouter"), "{text:?}");
        assert!(text.contains("Chat Completions"), "{text:?}");
        assert!(text.contains("https://example.com/v1"), "{text:?}");
        assert!(text.contains("API key"), "{text:?}");
        let name_row = plain(&wizard.lines(80)[2]);
        assert!(name_row.trim_end().ends_with("OpenRouter"), "{name_row:?}");
        assert_eq!(crate::wizard::components::width_of(&name_row), 80);
        assert!(text.contains("› Name"), "first row is selected: {text:?}");
        // The secrets never reach the frame.
        assert!(!text.contains(KEY), "{text:?}");
    }

    #[test]
    fn renaming_persists_and_keeps_the_provider_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(&path, vec![("acme", seeded("Acme", &["m1"], Some(KEY), 0))]);
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 0);
        feed(&mut wizard, b"\r"); // Name
        feed(&mut wizard, b"\x03"); // clear the field
        feed(&mut wizard, b"Renamed");
        feed(&mut wizard, b"\r"); // commit
        assert_eq!(wizard.breadcrumb(), "Providers / Renamed");
        let saved = wizard.take_saved().expect("rename publishes the config");
        assert!(saved.providers.contains_key("acme"), "id is stable");
        assert!(!saved.providers.contains_key("renamed"));
        assert_eq!(saved.providers["acme"].name.as_deref(), Some("Renamed"));
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded, saved);
        assert_eq!(reloaded.providers["acme"].name.as_deref(), Some("Renamed"));
    }

    #[test]
    fn protocol_change_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(&path, vec![("acme", seeded("Acme", &["m1"], None, 0))]);
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 0);
        feed(&mut wizard, b"\x1b[B"); // Protocol
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Acme / Protocol");
        feed(&mut wizard, b"\x1b[B"); // OpenAI Responses API
        feed(&mut wizard, b"\r");
        let saved = wizard.take_saved().expect("protocol publishes the config");
        assert_eq!(saved.providers["acme"].api, Api::Responses);
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded.providers["acme"].api, Api::Responses);
    }

    #[test]
    fn empty_name_and_invalid_base_url_are_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let original = seeded_config(&path, vec![("acme", seeded("Acme", &["m1"], None, 0))]);
        let mut wizard = Wizard::new(original.clone(), path.clone());
        open_detail(&mut wizard, 0);

        feed(&mut wizard, b"\r"); // Name
        feed(&mut wizard, b"\x03"); // clear
        feed(&mut wizard, b"\r"); // reject
        assert_eq!(wizard.breadcrumb(), "Providers / Acme / Name");
        assert!(!wizard.status().unwrap_or_default().is_empty());
        assert_eq!(Config::load(&path).unwrap().unwrap(), original);

        feed(&mut wizard, b"\x1b"); // back to the detail page
        assert_eq!(wizard.breadcrumb(), "Providers / Acme");
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Base URL
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x03"); // clear
        for url in ["ftp://x", "not a url"] {
            feed(&mut wizard, b"\x03\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f");
            feed(&mut wizard, url.as_bytes());
            feed(&mut wizard, b"\r");
            assert_eq!(wizard.breadcrumb(), "Providers / Acme / Base URL");
            assert!(
                !wizard.status().unwrap_or_default().is_empty(),
                "rejection status for {url:?}"
            );
            assert_eq!(Config::load(&path).unwrap().unwrap(), original);
            assert!(wizard.saved().is_none());
        }
    }

    #[test]
    fn duplicating_creates_the_copy_and_both_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![("openrouter", seeded("OpenRouter", &["m1"], None, 0))],
        );
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 0);
        feed(&mut wizard, b"\x1b[F"); // last row: Delete
        feed(&mut wizard, b"\x1b[A"); // Duplicate provider
        feed(&mut wizard, b"\r");

        let saved = wizard.take_saved().expect("duplicate publishes the config");
        assert!(saved.providers.contains_key("openrouter"));
        let copy = &saved.providers["openrouter-2"];
        assert_eq!(copy.name.as_deref(), Some("OpenRouter copy"));
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter copy");
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded, saved);
        assert_eq!(reloaded.providers.len(), 2);
    }

    #[test]
    fn model_list_opens_the_model_detail_and_esc_keeps_the_detail_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![("acme", seeded("Acme", &["model-a", "model-b"], None, 0))],
        );
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);
        feed(&mut wizard, b"\x1b[F"); // Delete
        feed(&mut wizard, b"\x1b[A\x1b[A\x1b[A"); // Models
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Acme / View models");
        let text = frame(&wizard, 80);
        assert!(text.contains("model-a"), "{text:?}");
        assert!(text.contains("model-b"), "{text:?}");
        assert_eq!(wizard.hints(), "↑↓ select    enter open    esc back");

        // The list is the way into the model detail pages (behaviour B2).
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Acme / model-a");
        assert_eq!(wizard.hints(), "↑↓ select    enter edit    esc back");
        assert!(frame(&wizard, 80).contains("Token limits"));

        // `Esc` unwinds one level and keeps the parent selections.
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / Acme / View models");
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / Acme");
        let detail = frame(&wizard, 80);
        assert!(
            detail.contains("› Models"),
            "selection retained: {detail:?}"
        );
    }

    #[test]
    fn esc_restores_the_parent_selection_on_every_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![
                ("alpha", seeded("Alpha", &["a"], None, 0)),
                ("beta", seeded("Beta", &["b"], None, 0)),
                ("gamma", seeded("Gamma", &["c"], None, 0)),
            ],
        );
        let mut wizard = Wizard::new(config, path);
        feed(&mut wizard, b"\x1b[B"); // Manage
        assert_eq!(wizard.root.selected, 1);
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Gamma
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Gamma");

        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
        assert_eq!(wizard.manage.list.selected, 2);
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers");
        assert_eq!(wizard.root.selected, 1);
    }

    // -- authentication / headers / delete / test connection ---------------

    /// Move to the provider-detail row with `index` (0 = Name) and open it.
    fn enter_detail_row(wizard: &mut Wizard, index: usize) {
        feed(wizard, b"\x1b[H");
        for _ in 0..index {
            feed(wizard, b"\x1b[B");
        }
        feed(wizard, b"\r");
    }

    /// Detail page of the seeded `OpenRouter` provider with the given key,
    /// model count and header count.
    fn open_seeded(path: &Path, key: Option<&str>, headers: usize) -> Wizard {
        let config = seeded_config(
            path,
            vec![(
                "openrouter",
                seeded("OpenRouter", &["m1", "m2"], key, headers),
            )],
        );
        let mut wizard = Wizard::new(config, path.to_path_buf());
        open_detail(&mut wizard, 0);
        wizard
    }

    #[test]
    fn authentication_page_shows_the_type_row_and_only_bullets() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = open_seeded(&path, Some(KEY), 0);
        enter_detail_row(&mut wizard, 3);

        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication"
        );
        assert_eq!(wizard.hints(), "enter select    esc back");
        let text = frame(&wizard, 80);
        assert!(text.contains("Type"), "{text:?}");
        assert!(text.contains("API key"), "{text:?}");
        assert!(text.contains("••••"), "masked bullets: {text:?}");
        assert!(!text.contains(KEY), "plaintext key leaked: {text:?}");
        for action in [
            "Replace API key",
            "Use environment variable",
            "Remove authentication",
        ] {
            assert!(text.contains(action), "missing {action}: {text:?}");
        }
        assert!(text.contains("› Replace API key"), "{text:?}");
        // The masked row carries nothing but bullets in its value column.
        let masked = wizard
            .lines(80)
            .into_iter()
            .map(|line| plain(&line))
            .find(|line| line.contains('•'))
            .expect("masked API key row");
        let value = masked.split_whitespace().last().unwrap();
        assert!(
            !value.is_empty() && value.chars().all(|glyph| glyph == '•'),
            "{masked:?}"
        );
        assert!(!wizard.hints().contains(KEY));
        assert!(!wizard.status().unwrap_or_default().contains(KEY));
        assert!(!format!("{wizard:?}").contains(KEY));
    }

    #[test]
    fn replacing_the_api_key_persists_through_config_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = open_seeded(&path, Some(KEY), 0);
        enter_detail_row(&mut wizard, 3);
        feed(&mut wizard, b"\r"); // Replace API key
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication / API key"
        );
        feed(&mut wizard, b"sk-test-456");
        feed(&mut wizard, b"\r");
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication"
        );
        let saved = wizard.take_saved().expect("the save publishes the config");
        assert_eq!(
            saved.providers["openrouter"].api_key.as_deref(),
            Some("sk-test-456")
        );
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(
            reloaded.providers["openrouter"].api_key.as_deref(),
            Some("sk-test-456")
        );
        let text = frame(&wizard, 80);
        assert!(text.contains("••••"), "{text:?}");
        assert!(!text.contains("sk-test-456"), "{text:?}");
    }

    #[test]
    fn choosing_an_environment_variable_clears_the_inline_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = open_seeded(&path, Some(KEY), 0);
        enter_detail_row(&mut wizard, 3);
        feed(&mut wizard, b"\x1b[B"); // Use environment variable
        feed(&mut wizard, b"\r");
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication / Environment variable"
        );
        feed(&mut wizard, b"OPENROUTER_API_KEY");
        feed(&mut wizard, b"\r");
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication"
        );
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        let provider = &reloaded.providers["openrouter"];
        assert_eq!(provider.api_key, None, "the inline key is cleared");
        assert_eq!(provider.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
        assert!(!frame(&wizard, 80).contains(KEY));
    }

    #[test]
    fn removing_authentication_clears_both_credential_forms() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut provider = seeded("OpenRouter", &["m1"], Some(KEY), 0);
        provider.api_key_env = Some("OPENROUTER_API_KEY".to_owned());
        let config = seeded_config(&path, vec![("openrouter", provider)]);
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 3);
        feed(&mut wizard, b"\x1b[F"); // Remove authentication
        feed(&mut wizard, b"\r");

        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Authentication"
        );
        let saved = wizard
            .take_saved()
            .expect("the removal publishes the config");
        let provider = &saved.providers["openrouter"];
        assert_eq!(provider.api_key, None);
        assert_eq!(provider.api_key_env, None);
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded.providers["openrouter"].api_key, None);
        assert_eq!(reloaded.providers["openrouter"].api_key_env, None);
        let text = frame(&wizard, 80);
        assert!(text.contains("None"), "type row reads None: {text:?}");
    }

    #[test]
    fn headers_add_edit_and_remove_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = open_seeded(&path, Some(KEY), 1);
        enter_detail_row(&mut wizard, 4);
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter / Headers");
        assert_eq!(wizard.hints(), "enter edit    del remove    esc back");
        let text = frame(&wizard, 80);
        assert!(text.contains("X-0"), "{text:?}");
        assert!(text.contains("v"), "{text:?}");
        assert!(text.contains("› X-0"), "{text:?}");
        assert!(text.contains("+ Add header"), "{text:?}");

        // Add: End selects the action, then name -> value.
        feed(&mut wizard, b"\x1b[F");
        feed(&mut wizard, b"\r");
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Headers / Name"
        );
        feed(&mut wizard, b"X-Title");
        feed(&mut wizard, b"\r");
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Headers / Value"
        );
        feed(&mut wizard, b"Nexi Agent");
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter / Headers");
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(
            reloaded.providers["openrouter"]
                .headers
                .get("X-Title")
                .map(String::as_str),
            Some("Nexi Agent")
        );

        // Edit: rename `X-0` and change its value.
        feed(&mut wizard, b"\x1b[H");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x03"); // clear the prefilled name
        feed(&mut wizard, b"X-Renamed");
        feed(&mut wizard, b"\r");
        feed(&mut wizard, b"\x03"); // clear the prefilled value
        feed(&mut wizard, b"https://example.com");
        feed(&mut wizard, b"\r");
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        let headers = &reloaded.providers["openrouter"].headers;
        assert!(!headers.contains_key("X-0"), "{headers:?}");
        assert_eq!(
            headers.get("X-Renamed").map(String::as_str),
            Some("https://example.com")
        );

        // Remove the selected header immediately.
        feed(&mut wizard, b"\x1b[H");
        feed(&mut wizard, b"\x1b[3~"); // Delete
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        let headers = &reloaded.providers["openrouter"].headers;
        assert!(!headers.contains_key("X-Renamed"), "{headers:?}");
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key("X-Title"));
    }

    #[test]
    fn an_empty_header_name_is_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let before = seeded_config(
            &path,
            vec![("openrouter", seeded("OpenRouter", &["m1"], None, 0))],
        );
        let mut wizard = Wizard::new(before.clone(), path.clone());
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 4);
        feed(&mut wizard, b"\r"); // + Add header
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Headers / Name"
        );
        feed(&mut wizard, b"\r"); // empty name
        assert_eq!(
            wizard.breadcrumb(),
            "Providers / OpenRouter / Headers / Name"
        );
        assert!(
            !wizard.status().unwrap_or_default().is_empty(),
            "the rejection is reported through status()"
        );
        assert_eq!(Config::load(&path).unwrap().unwrap(), before);
        assert!(wizard.saved().is_none());
    }

    #[test]
    fn delete_confirmation_defaults_to_cancel_and_esc_never_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let original = seeded_config(
            &path,
            vec![(
                "openrouter",
                seeded("OpenRouter", &["m1", "m2"], Some(KEY), 0),
            )],
        );
        let mut wizard = Wizard::new(original.clone(), path.clone());
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 8);
        assert_eq!(wizard.breadcrumb(), "Delete provider?");
        assert_eq!(wizard.hints(), "enter confirm    esc back");
        let text = frame(&wizard, 80);
        assert!(text.contains("OpenRouter"), "{text:?}");
        assert!(text.contains("2 models will also be removed."), "{text:?}");
        assert!(text.contains("› Cancel"), "Cancel is the default: {text:?}");
        assert!(text.contains("Delete provider"), "{text:?}");

        // Enter on the default `Cancel` closes without deleting.
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter");
        assert_eq!(Config::load(&path).unwrap().unwrap(), original);
        assert!(wizard.saved().is_none());

        // Esc never deletes, even with `Delete provider` selected.
        feed(&mut wizard, b"\x1b[F");
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Delete provider?");
        feed(&mut wizard, b"\x1b[B");
        feed(&mut wizard, b"\x1b");
        assert_eq!(wizard.breadcrumb(), "Providers / OpenRouter");
        assert_eq!(Config::load(&path).unwrap().unwrap(), original);
        assert!(wizard.saved().is_none());
    }

    #[test]
    fn deleting_a_provider_repairs_the_default_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut config = seeded_config(
            &path,
            vec![
                ("alpha", seeded("Alpha", &["a1"], None, 0)),
                ("beta", seeded("Beta", &["b1", "b2"], None, 0)),
            ],
        );
        config.default_model = "beta/b2".to_owned();
        config.save(&path).unwrap();
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 1); // Alpha, Beta
        enter_detail_row(&mut wizard, 8);
        feed(&mut wizard, b"\x1b[B"); // Delete provider
        feed(&mut wizard, b"\r");

        let saved = wizard
            .take_saved()
            .expect("the delete publishes the config");
        assert!(!saved.providers.contains_key("beta"));
        assert_eq!(saved.default_model, "alpha/a1");
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded, saved);
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
    }

    #[test]
    fn deleting_the_last_provider_clears_the_default_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut config = seeded_config(&path, vec![("acme", seeded("Acme", &["m1"], None, 0))]);
        config.default_model = "acme/m1".to_owned();
        config.save(&path).unwrap();
        let mut wizard = Wizard::new(config, path.clone());
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 8);
        feed(&mut wizard, b"\x1b[B");
        feed(&mut wizard, b"\r");

        let saved = wizard
            .take_saved()
            .expect("the delete publishes the config");
        assert!(saved.providers.is_empty());
        assert!(saved.default_model.is_empty(), "{:?}", saved.default_model);
        assert!(saved.select(None).is_err());
        let reloaded = Config::load(&path).unwrap().expect("config on disk");
        assert_eq!(reloaded, saved);
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
    }

    #[test]
    fn the_root_delete_action_lists_providers_and_reaches_the_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![
                ("alpha", seeded("Alpha", &["a1"], None, 0)),
                ("beta", seeded("Beta", &["b1"], None, 0)),
            ],
        );
        let mut wizard = Wizard::new(config, path);
        feed(&mut wizard, b"\x1b[B\x1b[B"); // Delete provider
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Providers / Delete");
        assert_eq!(wizard.hints(), "↑↓ select    enter continue    esc back");
        let text = frame(&wizard, 80);
        assert!(text.contains("Alpha"), "{text:?}");
        assert!(text.contains("Beta"), "{text:?}");

        feed(&mut wizard, b"\x1b[B"); // Beta
        feed(&mut wizard, b"\r");
        assert_eq!(wizard.breadcrumb(), "Delete provider?");
        assert!(frame(&wizard, 80).contains("Beta"));

        feed(&mut wizard, b"\x1b[B"); // Delete provider
        feed(&mut wizard, b"\r");
        // The root path returns to the (refreshed) selection list.
        assert_eq!(wizard.breadcrumb(), "Providers / Delete");
        let saved = wizard
            .take_saved()
            .expect("the delete publishes the config");
        assert_eq!(saved.providers.len(), 1);
        assert!(saved.providers.contains_key("alpha"));
    }

    #[test]
    fn test_connection_reports_the_real_outcome() {
        let server = mock(vec![(200, MODELS.to_owned())]);
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut provider = seeded("OpenRouter", &["m1"], Some(KEY), 1);
        provider.base_url = server.url.clone();
        let config = seeded_config(&path, vec![("openrouter", provider)]);
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 6);

        assert!(wizard.busy(), "the worker is in flight");
        assert_eq!(wizard.status(), Some("Testing connection…"));
        wait(&mut wizard, |wizard| !wizard.busy());
        assert!(!wizard.busy(), "the worker finished");
        assert_eq!(wizard.status(), Some("Connected · 2 models"));
        let request = server
            .requests
            .recv_timeout(Duration::from_secs(5))
            .expect("the test reached the server");
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "/models");
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name == "authorization" && value == &format!("Bearer {KEY}")),
            "bearer key sent: {:?}",
            request.headers
        );
    }

    #[test]
    fn test_connection_reports_the_http_status_on_failure() {
        let server = mock(vec![(401, r#"{"error":"nope"}"#.to_owned())]);
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut provider = seeded("OpenRouter", &["m1"], Some(KEY), 0);
        provider.base_url = server.url.clone();
        let config = seeded_config(&path, vec![("openrouter", provider)]);
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 6);
        wait(&mut wizard, |wizard| !wizard.busy());

        assert_eq!(wizard.status(), Some("401 Unauthorized"));
        assert!(!frame(&wizard, 80).contains(KEY));
        assert!(wizard.saved().is_none(), "testing never writes the config");
    }

    #[test]
    fn leaving_the_detail_page_ignores_a_late_connection_reply() {
        let url = mock_delayed(Duration::from_millis(250), MODELS);
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut provider = seeded("OpenRouter", &["m1"], Some(KEY), 0);
        provider.base_url = url;
        let config = seeded_config(&path, vec![("openrouter", provider)]);
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);
        enter_detail_row(&mut wizard, 6);
        assert!(wizard.busy());
        feed(&mut wizard, b"\x1b"); // back to the manage list
        assert!(!wizard.busy(), "leaving abandons the test");
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");

        // The worker is still running; its stale reply must not touch the UI.
        std::thread::sleep(Duration::from_millis(400));
        for _ in 0..20 {
            wizard.poll();
        }
        assert_eq!(wizard.breadcrumb(), "Providers / Manage");
        assert_eq!(wizard.status(), None);
    }

    #[test]
    fn busy_tracks_the_model_fetch() {
        let url = mock_delayed(Duration::from_millis(150), MODELS);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &url);
        assert!(wizard.busy(), "fetch in flight");
        wait(&mut wizard, |wizard| !wizard.busy());
        assert!(!wizard.busy(), "fetch finished");
    }

    /// Walk the add flow to the review page with one manually added model.
    fn reach_review(wizard: &mut Wizard) {
        reach_models(wizard, "OpenRouter", "https://openrouter.ai/api/v1", KEY);
        feed(wizard, b"\x1b[B"); // Add manually
        feed(wizard, b"\r");
        feed(wizard, b"gpt-4.1\r"); // add the ids
        feed(wizard, b"\r"); // continue to review
        assert!(frame(wizard, 80).contains("6/6"));
    }

    #[test]
    fn tall_pages_scroll_to_keep_the_selected_row_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let mut wizard = start(&path);
        reach_review(&mut wizard);

        // No height reported yet: the whole frame is returned.
        assert_eq!(wizard.lines(80).len(), 13, "full review frame");
        assert!(frame(&wizard, 80).contains("Save provider"));

        // A 10-row terminal shows 6 lines; the selected action stays inside.
        wizard.set_rows(10);
        assert_eq!(wizard.lines(80).len(), 6, "rows*3/5 window");
        assert_eq!(wizard.desired_height(), 6, "height matches the window");
        let text = frame(&wizard, 80);
        assert!(text.contains("› Save provider"), "{text:?}");
        feed(&mut wizard, b"\x1b[B");
        let text = frame(&wizard, 80);
        assert!(text.contains("› Edit configuration"), "{text:?}");
        feed(&mut wizard, b"\x1b[B");
        let text = frame(&wizard, 80);
        assert!(text.contains("› Discard"), "{text:?}");

        // A tall terminal shows everything again, hints included.
        wizard.set_rows(24);
        assert_eq!(wizard.lines(80).len(), 13);
        let text = frame(&wizard, 80);
        assert!(text.contains("Save provider"), "{text:?}");
        assert!(text.contains("Discard"), "{text:?}");
        assert!(text.contains("enter confirm"), "{text:?}");
    }

    #[test]
    fn ctrl_a_selects_filtered_rows_and_ctrl_d_clears_without_closing() {
        let mock = mock(vec![(200, MODELS.to_owned())]);
        let mut wizard = start(Path::new("/tmp/config.toml"));
        reach_fetch(&mut wizard, &mock.url);
        wait(&mut wizard, |wizard| {
            matches!(wizard.add.fetch_state, FetchState::Ready)
        });

        // Space and Tab both toggle the selected row.
        feed(&mut wizard, b" ");
        assert_eq!(wizard.add.fetch_models.selected_count(), 1);
        feed(&mut wizard, b"\t");
        assert_eq!(wizard.add.fetch_models.selected_count(), 0);

        // Ctrl+A selects everything, Ctrl+D clears it and keeps the wizard.
        assert!(wizard.input(b"\x01"), "ctrl+a never closes the wizard");
        assert_eq!(wizard.add.fetch_models.selected_count(), 2);
        assert!(wizard.input(b"\x04"), "ctrl+d never closes the wizard");
        assert_eq!(wizard.add.fetch_models.selected_count(), 0);
        assert_eq!(wizard.breadcrumb(), "Providers / Add / Models");

        // With a filter active, Ctrl+A only selects the filtered rows.
        feed(&mut wizard, b"local");
        assert!(fetch_frame(&wizard).contains("0 selected · 2 available"));
        feed(&mut wizard, b"\x01");
        assert_eq!(wizard.add.fetch_models.selected_count(), 1);
        assert!(
            wizard.add.fetch_models.rows[1].checked,
            "the matching row is selected"
        );
        assert!(
            !wizard.add.fetch_models.rows[0].checked,
            "the filtered-out row stays unselected"
        );
    }

    #[test]
    fn wheel_and_click_move_the_manage_selection_and_scroll() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let providers: Vec<(String, Provider)> = (0..10)
            .map(|index| {
                (
                    format!("p{index}"),
                    seeded(&format!("P{index}"), &[], None, 0),
                )
            })
            .collect();
        let config = Config {
            providers: providers.into_iter().collect(),
            ..Config::default()
        };
        let mut wizard = Wizard::new(config, path);
        open_manage(&mut wizard);

        // Wheel down scrolls the list once the selection leaves the window.
        for _ in 0..7 {
            feed(&mut wizard, b"\x1b[<65;1;2M");
        }
        assert_eq!(wizard.manage.list.selected, 7);
        assert_eq!(wizard.manage.list.scroll_top(), 0);
        feed(&mut wizard, b"\x1b[<65;1;2M");
        assert_eq!(wizard.manage.list.selected, 8);
        assert_eq!(wizard.manage.list.scroll_top(), 1, "window scrolled");
        feed(&mut wizard, b"\x1b[<64;1;2M");
        assert_eq!(wizard.manage.list.selected, 7);

        // Clicking the first visible provider row selects it.
        feed(&mut wizard, b"\x1b[H");
        assert_eq!(wizard.manage.list.scroll_top(), 0);
        feed(&mut wizard, b"\x1b[<0;5;5M");
        assert_eq!(wizard.manage.list.selected, 0);
        assert!(frame(&wizard, 80).contains("› P0"));
        // The search row and its blank line are not clickable rows.
        feed(&mut wizard, b"\x1b[<0;5;3M");
        assert_eq!(wizard.manage.list.selected, 0);
    }

    #[test]
    fn wheel_and_click_move_the_detail_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = config_path(&dir);
        let config = seeded_config(
            &path,
            vec![("openrouter", seeded("OpenRouter", &["m1"], Some(KEY), 0))],
        );
        let mut wizard = Wizard::new(config, path);
        open_detail(&mut wizard, 0);

        feed(&mut wizard, b"\x1b[<65;1;2M");
        assert_eq!(
            wizard
                .manage
                .detail
                .selected_row()
                .map(|row| row.label.as_str()),
            Some("Protocol")
        );
        feed(&mut wizard, b"\x1b[<64;1;2M");
        assert_eq!(
            wizard
                .manage
                .detail
                .selected_row()
                .map(|row| row.label.as_str()),
            Some("Name")
        );

        // The blank row before the commands is not clickable; the command
        // rows below it are (title 1, blank 2, six fields 3-8, blank 9).
        feed(&mut wizard, b"\x1b[<0;3;9M");
        assert_eq!(
            wizard
                .manage
                .detail
                .selected_row()
                .map(|row| row.label.as_str()),
            Some("Name")
        );
        feed(&mut wizard, b"\x1b[<0;3;12M");
        assert_eq!(
            wizard
                .manage
                .detail
                .selected_row()
                .map(|row| row.label.as_str()),
            Some("Delete provider")
        );
    }
}
