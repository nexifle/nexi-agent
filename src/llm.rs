#[path = "llm/calls.rs"]
mod calls;
#[path = "llm/context.rs"]
pub(crate) mod context;
#[path = "llm/diff.rs"]
mod diff;
#[path = "llm/http.rs"]
mod http;
#[path = "llm/images.rs"]
mod images;
#[path = "llm/results.rs"]
pub(crate) mod results;
#[path = "llm/retry.rs"]
mod retry;
use calls::Calls;
pub use calls::{McpDetail, Progress, StreamingCall};
use tools::Tools;
#[path = "llm/compact.rs"]
mod compact;
#[path = "llm/local.rs"]
mod local;
#[path = "llm/remote.rs"]
mod remote;
#[path = "llm/stream.rs"]
mod stream;
#[path = "llm/tokens.rs"]
mod tokens;
#[path = "llm/tools.rs"]
pub mod tools;
use crate::config::Tristate;
use crate::config::validate_base_url;
use crate::config::{Budget, Config, Effort, EffortValue, ModelSettings, Provider, RequestFormat};

/// A reply that carried neither text nor tool calls.
pub(super) const EMPTY_REPLY: &str = "The provider returned no text";
/// Sent when the provider answers with nothing, so the turn can continue.
const EMPTY_REPLY_NUDGE: &str = "The last response was empty: it carried no answer text and no tool call. Pick up where you left off - either run the next tool call you need, or send the user your reply.";
/// Nudges allowed per turn before the empty reply fails it.
const EMPTY_REPLY_NUDGES: u8 = 2;
/// Default `User-Agent` header sent when a provider does not configure one.
const USER_AGENT: &str = concat!("nexi-agent/", env!("CARGO_PKG_VERSION"));
use crate::usage::{Reply, RequestKind, Usage};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::{env, fmt, str::FromStr, time::Duration};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Api {
    ChatCompletions,
    Responses,
}

impl Api {
    /// Configuration spelling of this protocol (`chat-completions`, `responses`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
        }
    }
}

impl fmt::Display for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Api {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "chat-completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            other => bail!("Unknown protocol '{other}' (use 'chat-completions' or 'responses')"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Image(String);

impl Image {
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let mime = match data {
            [137, 80, 78, 71, 13, 10, 26, 10, ..] => "image/png",
            [255, 216, 255, ..] => "image/jpeg",
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
            _ if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => "image/webp",
            _ => bail!("Image must be a PNG, JPEG, GIF, or WebP file"),
        };
        Ok(Self(format!(
            "data:{mime};base64,{}",
            STANDARD.encode(data)
        )))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Message {
    User {
        text: String,
        images: Vec<Image>,
    },
    /// Harness notification rendered as a separate root user-role message.
    Notice(String),
    Assistant(String),
    Checkpoint {
        endpoint: String,
        model: String,
        items: Vec<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fallback: Vec<Value>,
    },
    /// Completed protocol items between a user prompt and the final answer.
    /// They can contain raw tool data and provider-specific call IDs.
    Exchange {
        endpoint: String,
        model: String,
        items: Vec<Value>,
    },
}

/// Move queued notices into root context without touching pending tool state.
/// Returns whether any pending notice was ingested.
fn ingest_notifications(tools: &Tools) -> Result<bool> {
    let pending: Vec<_> = tools
        .take_notifications()
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect();
    if pending.is_empty() {
        return Ok(false);
    }
    let mut context = tools.context.borrow_mut();
    for text in pending {
        context.ingest_notice(text)?;
    }
    Ok(true)
}

impl Api {
    fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat/completions",
            Self::Responses => "responses",
        }
    }

    fn input_key(self) -> &'static str {
        match self {
            Self::ChatCompletions => "messages",
            Self::Responses => "input",
        }
    }

    fn user_message(self, text: &str, images: &[Image]) -> Value {
        let urls: Vec<String> = images.iter().map(|Image(url)| url.clone()).collect();
        self.user_message_urls(text, &urls)
    }

    pub(super) fn user_message_urls(self, text: &str, image_urls: &[String]) -> Value {
        if image_urls.is_empty() {
            return json!({"role":"user","content":text});
        }
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(match self {
                Self::ChatCompletions => json!({"type":"text","text":text}),
                Self::Responses => json!({"type":"input_text","text":text}),
            });
        }
        for url in image_urls {
            content.push(match self {
                Self::ChatCompletions => {
                    json!({"type":"image_url","image_url":{"url":url}})
                }
                Self::Responses => {
                    json!({"type":"input_image","image_url":url})
                }
            });
        }
        json!({"role":"user","content":content})
    }

    /// Applies the per-model thinking configuration to a request body.
    ///
    /// Without a `thinking` block this is exactly the legacy behaviour and the
    /// emitted body is byte-identical (no key is touched when
    /// `reasoning_effort` is unset). With a block the effort is resolved
    /// (`default_effort`, else `reasoning_effort`), mapped through
    /// `thinking.mapping` — `Omit`/`Unsupported` send nothing — and shaped by
    /// `thinking.format`:
    ///
    /// - `Auto` (or unset) keeps the protocol default: `reasoning.effort` for
    ///   Responses, root `reasoning_effort` for Chat Completions.
    /// - `ReasoningEffort` always writes root `reasoning_effort`.
    /// - `ReasoningEffortNested` always writes `reasoning.effort`.
    /// - `ThinkingBudget` writes `thinking.budget_tokens`.
    /// - `Custom(path)` writes the dotted path, creating objects as needed.
    pub(crate) fn thinking(self, body: &mut Value, settings: &ModelSettings) {
        let Some(thinking) = settings.thinking.as_ref() else {
            if let Some(effort) = &settings.reasoning_effort {
                match self {
                    Self::Responses => body["reasoning"] = json!({"effort":effort}),
                    Self::ChatCompletions => body["reasoning_effort"] = json!(effort),
                }
            }
            return;
        };
        // Resolve the effort: the configured default wins, then the legacy
        // `reasoning_effort` string. A `reasoning_effort` that is not one of the
        // seven efforts is still sent verbatim, because providers accept values
        // such as `none`.
        let effort_value = match thinking.default_effort {
            Some(effort) => Some(
                thinking
                    .mapping
                    .get(&effort)
                    .cloned()
                    // No mapping entry: send the documented spelling (`off` … `max`).
                    .unwrap_or_else(|| EffortValue::String(effort.as_str().to_owned())),
            ),
            None => settings
                .reasoning_effort
                .as_ref()
                .map(|raw| match Effort::parse(raw) {
                    Some(effort) => thinking
                        .mapping
                        .get(&effort)
                        .cloned()
                        .unwrap_or_else(|| EffortValue::String(raw.clone())),
                    None => EffortValue::String(raw.clone()),
                }),
        };
        // `Omit` and `Unsupported` deliberately produce no payload at all, and
        // they suppress a fixed `budget` too: an effort the provider explicitly
        // cannot express must send nothing rather than a different payload.
        let suppressed = matches!(
            &effort_value,
            Some(EffortValue::Omit | EffortValue::Unsupported)
        );
        let payload = effort_value.as_ref().and_then(effort_json);
        // A thinking budget comes from the mapped token count, or from a fixed
        // `budget` when the mapping carries something else. A fixed budget is only
        // the fallback for requests without a resolved effort; it never rescues an
        // effort that the mapping marked as omitted or unsupported.
        let budget_tokens = match &effort_value {
            Some(EffortValue::Tokens(tokens)) => Some(*tokens),
            _ if suppressed => None,
            _ => thinking.budget.and_then(Budget::tokens),
        };
        match thinking.format.as_ref() {
            Some(RequestFormat::ReasoningEffort) => {
                if let Some(value) = payload {
                    body["reasoning_effort"] = value;
                }
            }
            Some(RequestFormat::ReasoningEffortNested) => {
                if let Some(value) = payload {
                    body["reasoning"] = json!({"effort":value});
                }
            }
            Some(RequestFormat::ThinkingBudget) => {
                if let Some(tokens) = budget_tokens {
                    body["thinking"] = json!({"budget_tokens":tokens});
                }
            }
            Some(RequestFormat::Custom(path)) => {
                let value = payload.or_else(|| budget_tokens.map(|tokens| json!(tokens)));
                if let Some(value) = value {
                    set_path(body, path, value);
                }
            }
            // `Auto` and an unset format keep the protocol default.
            Some(RequestFormat::Auto) | None => {
                if let Some(value) = payload {
                    match self {
                        Self::Responses => body["reasoning"] = json!({"effort":value}),
                        Self::ChatCompletions => body["reasoning_effort"] = value,
                    }
                }
            }
        }
    }

    /// Writes the output token limit when the model configures one:
    /// `default_output_tokens` wins over `max_output_tokens`.
    ///
    /// Chat Completions always uses `max_tokens`, which is also what
    /// `compatibility.max_tokens_field = enabled` asks for, so the flag changes
    /// nothing there. The Responses API has no `max_tokens` field at all, so the
    /// flag is ignored for it and the protocol field `max_output_tokens` is used.
    fn output_limit(self, body: &mut Value, settings: &ModelSettings) {
        let Some(limit) = settings
            .default_output_tokens
            .or(settings.max_output_tokens)
        else {
            return;
        };
        let field = match self {
            Self::ChatCompletions => "max_tokens",
            Self::Responses => "max_output_tokens",
        };
        body[field] = json!(limit.get());
    }

    #[cfg(test)]
    fn reply(self, body: &Value) -> Result<String> {
        self.reply_text(body, false)
    }

    fn reply_text(self, body: &Value, pending: bool) -> Result<String> {
        if let Some(error) = body["error"]["message"].as_str() {
            bail!("{error}");
        }
        let text = match self {
            Self::ChatCompletions => {
                let choice = &body["choices"][0];
                ensure!(
                    choice["finish_reason"] != "length",
                    "The response reached the token limit and was truncated"
                );
                let message = &choice["message"];
                message["content"]
                    .as_str()
                    .or_else(|| message["refusal"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            }
            Self::Responses => {
                if let Some(status) = body["status"].as_str() {
                    ensure!(
                        status == "completed",
                        "Responses API status: {status} ({})",
                        body["incomplete_details"]["reason"]
                    );
                }
                let mut parts = Vec::new();
                for item in body["output"]
                    .as_array()
                    .context("Response is missing the output array")?
                {
                    if item["type"] != "message" {
                        continue;
                    }
                    for part in item["content"]
                        .as_array()
                        .context("Message is missing the content array")?
                    {
                        match part["type"].as_str() {
                            Some("output_text") => {
                                parts.push(part["text"].as_str().context("Invalid text")?)
                            }
                            Some("refusal") => {
                                parts.push(part["refusal"].as_str().context("Invalid refusal")?)
                            }
                            _ => {}
                        }
                    }
                }
                parts.join("\n")
            }
        };
        ensure!(pending || !text.trim().is_empty(), EMPTY_REPLY);
        Ok(text)
    }
}

/// JSON value a mapped effort sends, or `None` when the mapping says the
/// provider must not receive a thinking payload for that effort.
fn effort_json(value: &EffortValue) -> Option<Value> {
    match value {
        EffortValue::String(text) => Some(json!(text)),
        EffortValue::Tokens(tokens) => Some(json!(tokens)),
        EffortValue::Bool(flag) => Some(json!(flag)),
        EffortValue::Omit | EffortValue::Unsupported => None,
    }
}

/// JSON number for an `f32` setting: the shortest decimal form that round-trips
/// as `f32`, so `0.2` stays `0.2` instead of becoming `0.20000000298023224`.
fn narrow(value: f32) -> Value {
    value
        .to_string()
        .parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map_or_else(|| json!(value), Value::Number)
}

/// Writes `value` at a dotted JSON path such as `thinking.budget_tokens`,
/// creating intermediate objects. An empty path is a no-op.
fn set_path(body: &mut Value, path: &str, value: Value) {
    let mut segments = path.split('.').filter(|segment| !segment.is_empty());
    let Some(first) = segments.next() else {
        return;
    };
    let rest: Vec<&str> = segments.collect();
    if rest.is_empty() {
        body[first] = value;
        return;
    }
    let mut cursor = &mut body[first];
    for (index, segment) in rest.iter().enumerate() {
        if !cursor.is_object() {
            *cursor = json!({});
        }
        if index + 1 == rest.len() {
            cursor[*segment] = value;
            return;
        }
        cursor = &mut cursor[*segment];
    }
}

/// Outcome of one slash skill invocation before it is reported to the UI.
enum SlashSkill {
    Loaded,
    Cached,
    Failed(String),
}

/// Report one slash skill attempt: Started always precedes Finished, and a
/// repeated load renames the finished row to `skill_cached`.
fn emit_slash_skill(
    progress: &mut dyn FnMut(Progress) -> Result<()>,
    name: &str,
    outcome: &SlashSkill,
) -> Result<()> {
    progress(Progress::Started {
        edit_ops: None,
        name: "load_skill".into(),
        target: name.to_owned(),
    })?;
    let (error, name) = match outcome {
        SlashSkill::Loaded => (None, None),
        SlashSkill::Cached => (None, Some("skill_cached")),
        SlashSkill::Failed(error) => (Some(error.clone()), None),
    };
    progress(Progress::Finished {
        error,
        name,
        target: None,
    })
}

#[derive(Clone)]
pub struct Llm {
    http: Client,
    runtime: std::sync::Arc<tokio::runtime::Runtime>,
    endpoint: Url,
    key: Option<String>,
    headers: HeaderMap,
    api: Api,
    model: String,
    settings: ModelSettings,
    max_retries: u32,
    #[cfg(test)]
    request_timeout_secs: u64,
    policy: compact::Policy,
    pub effort: Option<String>,
}

/// Lazily constructed process-wide Tokio runtime shared by all LLM clients
/// and the MCP manager so concurrent instances do not spawn duplicate reactors.
pub(crate) fn shared_runtime() -> Result<std::sync::Arc<tokio::runtime::Runtime>> {
    static SHARED_RUNTIME: std::sync::OnceLock<
        std::result::Result<std::sync::Arc<tokio::runtime::Runtime>, String>,
    > = std::sync::OnceLock::new();
    let slot = SHARED_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(4)
            .thread_name("nexi-io")
            .enable_all()
            .build()
            .map(std::sync::Arc::new)
            .map_err(|err| format!("Could not start the async I/O runtime: {err}"))
    });
    slot.clone().map_err(|err| anyhow::anyhow!(err))
}

impl Llm {
    #[cfg(test)]
    pub fn new(provider: &Provider, model: &str) -> Result<Self> {
        Self::with_config(provider, model, &Config::default())
    }

    pub(crate) fn with_config(provider: &Provider, model: &str, config: &Config) -> Result<Self> {
        let key = match provider.api_key_env.as_ref() {
            // The environment variable always wins over an inline key, so a
            // missing or blank variable is an error even when `api_key` is set.
            Some(name) => Some(
                env::var(name)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .with_context(|| format!("Environment variable {name} is not set"))?,
            ),
            None => provider.api_key.clone().filter(|s| !s.trim().is_empty()),
        };
        let settings = provider.settings.get(model).cloned().unwrap_or_default();
        // A per-model `api` overrides the provider protocol for both the
        // endpoint and the body shape.
        let api = settings.api.unwrap_or(provider.api);
        validate_base_url(&provider.base_url)?;
        let base = Url::parse(&provider.base_url)?;
        let endpoint = Url::parse(&format!(
            "{}/{}",
            base.as_str().trim_end_matches('/'),
            api.path()
        ))?;
        let headers = custom_headers(provider, &settings, key.is_some())?;
        let advanced = settings.advanced.as_ref();
        let timeout = advanced
            .and_then(|advanced| advanced.request_timeout_secs)
            .unwrap_or(config.request_timeout_secs);
        let max_retries = advanced
            .and_then(|advanced| advanced.max_retries)
            .unwrap_or(config.max_retries);
        // One retry budget covers transport, HTTP and stream failures.
        let idle_timeout = Duration::from_secs(timeout);
        let http = Client::builder()
            .connect_timeout(idle_timeout.min(Duration::from_secs(30)))
            .read_timeout(idle_timeout)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(45))
            .cookie_store(true)
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        // Share one connection driver runtime across all clients in this process.
        let runtime = shared_runtime()?;
        Ok(Self {
            http,
            runtime,
            endpoint,
            key,
            headers,
            api,
            model: model.to_owned(),
            effort: match settings.thinking.as_ref().and_then(|t| t.default_effort) {
                Some(effort) => Some(effort.as_str().to_owned()),
                None => settings.reasoning_effort.clone(),
            },
            max_retries,
            #[cfg(test)]
            request_timeout_secs: timeout,
            policy: compact::Policy::new(&Config::default(), &settings),
            settings,
        }
        .with_compaction(config))
    }

    /// Returns a client handle with an explicit thinking effort override while
    /// sharing the underlying HTTP client and Tokio runtime. Callers must verify
    /// `supports_effort` before calling this method.
    pub(crate) fn with_effort(mut self, level: Effort) -> Self {
        self.settings
            .thinking
            .get_or_insert_default()
            .default_effort = Some(level);
        self.effort = Some(level.as_str().to_owned());
        self
    }

    #[cfg(test)]
    pub(crate) fn timeout_secs(&self) -> u64 {
        self.request_timeout_secs
    }

    #[cfg(test)]
    pub(crate) fn max_retries(&self) -> u32 {
        self.max_retries
    }

    #[cfg(test)]
    pub(crate) fn with_compaction_headroom(mut self, tools: &Tools, headroom: u64) -> Self {
        // Place the default 75% threshold relative to the actual mandatory request.
        let prefix = tokens::measure_value(&self.prepare_request(tools).unwrap().body).text_tokens;
        self.settings.context_window =
            std::num::NonZeroU64::new(((prefix + headroom) * 4).div_ceil(3));
        self.with_compaction(&Config::default())
    }

    fn request(&self, tools: &Tools) -> Result<Value> {
        let input = vec![self.api.user_message(&tools.initial_context()?, &[])];
        let mut body = json!({"model":self.model});
        body[self.api.input_key()] = Value::Array(input);
        if self.api == Api::Responses {
            body["store"] = json!(false);
        }
        Ok(body)
    }

    #[cfg(test)]
    pub fn complete(&self, history: &[Message]) -> Result<Reply> {
        self.complete_with(history, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub fn complete_with(
        &self,
        history: &[Message],
        emit: impl FnMut(&str, Usage) -> Result<()>,
    ) -> Result<Reply> {
        let dir = tempfile::tempdir()?;
        self.turn(history, &Tools::new(dir.path())?, emit, |_| Ok(()))
    }

    pub fn turn(
        &self,
        incoming: &[Message],
        tools: &Tools,
        emit: impl FnMut(&str, Usage) -> Result<()>,
        progress: impl FnMut(Progress) -> Result<()>,
    ) -> Result<Reply> {
        let mut emit = emit;
        self.turn_with_usage(
            incoming,
            tools,
            |text, usage, _| emit(text, usage),
            progress,
            |_, _, _| Ok(()),
        )
    }

    /// Like [`Self::turn`], also reporting each completed intermediate request's
    /// kind, usage, and estimated output tokens. The final conversation request
    /// is returned via `Ok(Reply)`.
    pub(crate) fn turn_with_usage(
        &self,
        incoming: &[Message],
        tools: &Tools,
        emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        progress: impl FnMut(Progress) -> Result<()>,
        on_intermediate: impl FnMut(RequestKind, Usage, u64) -> Result<()>,
    ) -> Result<Reply> {
        let mut active = self.clone();
        active.turn_with_usage_mut(incoming, tools, emit, progress, on_intermediate)
    }

    pub(crate) fn turn_with_usage_mut(
        &mut self,
        incoming: &[Message],
        tools: &Tools,
        mut emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        mut progress: impl FnMut(Progress) -> Result<()>,
        mut on_intermediate: impl FnMut(RequestKind, Usage, u64) -> Result<()>,
    ) -> Result<Reply> {
        let mut commit = TurnCommit::new(tools);
        let result = self.run_turn(
            incoming,
            tools,
            &mut commit,
            &mut emit,
            &mut progress,
            &mut on_intermediate,
        );
        // A late call must not resolve against a finished turn's catalog.
        tools.clear_mcp();
        // An interruption keeps the original request, delivered steers, and
        // complete tool pairs. Partial model output is never ingested.
        let rollback = result.is_err() && !tools.cancelled();
        if rollback {
            let needs_abort =
                commit.start < tools.context.borrow().len() || commit.pending_checkpoint;
            if needs_abort {
                if commit.transient_error {
                    tools.context.borrow_mut().abort_transient(commit.start)?;
                } else {
                    tools.context.borrow_mut().abort(commit.start)?;
                }
            } else {
                tools.context.borrow_mut().clear_pending();
            }
            tools.context.borrow_mut().window = commit.window;
        }
        let persisted = tools.context.borrow_mut().persist(commit.start);
        if rollback && commit.pending_checkpoint {
            progress(Progress::CompactionRolledBack)?;
        }
        persisted?;
        result
    }

    fn prepare_request(&self, tools: &Tools) -> Result<PreparedTurn> {
        let mode = self
            .settings
            .capabilities
            .as_ref()
            .and_then(|c| c.streaming)
            .unwrap_or(Tristate::Auto);
        let mut body = self.request(tools)?;
        self.api.thinking(&mut body, &self.settings);
        self.api.output_limit(&mut body, &self.settings);
        apply_advanced(&mut body, &self.settings);
        if mode.resolve() {
            body["stream"] = json!(true);
            if self.api == Api::ChatCompletions && body.get("stream_options").is_none() {
                body["stream_options"] = json!({"include_usage":true});
            }
        } else {
            body.as_object_mut().unwrap().remove("stream_options");
        }
        let caps = self.settings.capabilities.as_ref();
        if caps.and_then(|c| c.prompt_caching) == Some(Tristate::Enabled)
            && body.get("prompt_cache_key").is_none()
        {
            // The shared hint stays when no MCP tool is advertised; a session
            // whose prefix carries MCP descriptors routes to its own identity,
            // so a supervisor and a child no longer claim the same prefix.
            body["prompt_cache_key"] =
                json!(tools.mcp_identity().unwrap_or_else(|| "nexi-v1".to_owned()));
        }
        let system = caps.and_then(|c| c.system_message) != Some(Tristate::Disabled);
        let extra_instructions = body
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = self.api.input_key();
        let mut prepared = PreparedTurn {
            body,
            mode,
            system,
            extra_instructions,
            parallel: true,
            limit: self.max_retries,
            key,
            prefix: 0,
            scope_hash: compact::scope_hash(self.endpoint.as_str(), &self.model),
        };
        prepared.refresh_catalog(self.api, tools)?;
        if prepared.body["tool_choice"] == "none" {
            prepared.body["tool_choice"] = json!("auto");
        }
        if let Some(setting) = caps
            .and_then(|c| c.parallel_tool_calls)
            .filter(|s| *s != Tristate::Auto)
        {
            prepared.body["parallel_tool_calls"] = json!(setting.resolve());
        }
        // Auto leaves negotiation to the endpoint: a returned batch is enough
        // evidence of support. Never relax a local opt-out on HTTP fallback.
        prepared.parallel = prepared.body["parallel_tool_calls"] != false;
        prepared.prefix = prepared.body[key]
            .as_array()
            .context("Expected a message list")?
            .len();
        Ok(prepared)
    }

    fn needs_compaction(&self, tools: &Tools, base_body: &Value) -> bool {
        if !tools.context.borrow().has_compactable_history_for(self) {
            return false;
        }
        let (window, estimate) = {
            let context = tools.context.borrow();
            (context.window, context.estimate)
        };
        if self.policy.due_with_estimate(window, estimate) {
            return true;
        }
        tools
            .context
            .borrow_mut()
            .exceeds_budget(self, tools, base_body)
    }

    /// Run immediate compaction while idle. When `manual` is `false`, compact
    /// only if the active context exceeds the client's current compaction
    /// policy or shrunk input budget; when `manual` is `true`, always compact
    /// when there is compactable history. Returns `Ok(true)` when compaction
    /// ran, or `Ok(false)` when nothing needed to be compacted.
    pub(crate) fn compact_now(
        &self,
        tools: &Tools,
        manual: bool,
        mut emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        mut progress: impl FnMut(Progress) -> Result<()>,
        mut on_intermediate: impl FnMut(RequestKind, Usage, u64) -> Result<()>,
    ) -> Result<bool> {
        if !tools.context.borrow().has_compactable_history_for(self) {
            return Ok(false);
        }
        tools.freeze_mcp();
        let result = (|| -> Result<bool> {
            let prepared = self.prepare_request(tools)?;
            if !manual && !self.needs_compaction(tools, &prepared.body) {
                return Ok(false);
            }
            let start = tools.context.borrow().len();
            let window = tools.context.borrow().window;
            let trigger = if manual {
                CompactTrigger::Manual
            } else {
                CompactTrigger::Auto
            };
            let outcome = run_compact(
                self,
                tools,
                &prepared,
                trigger,
                &mut progress,
                &mut on_intermediate,
                &mut emit,
            );
            match outcome {
                Ok(()) => {
                    tools.context.borrow_mut().persist(start)?;
                    Ok(true)
                }
                Err(error) => {
                    let _ = tools.context.borrow_mut().abort(start);
                    tools.context.borrow_mut().window = window;
                    let _ = tools.context.borrow_mut().persist(start);
                    Err(error)
                }
            }
        })();
        tools.clear_mcp();
        result
    }

    /// Load one slash-selected skill and archive its tagged instructions as a
    /// scoped exchange. Only the root conversation accepts slash invocations,
    /// so subagent mail cannot bypass manual-only loading.
    fn apply_slash_skill(
        &self,
        tools: &Tools,
        name: &str,
        removed: &[String],
    ) -> Result<Option<SlashSkill>> {
        if tools
            .member
            .as_ref()
            .is_some_and(|member| !member.is_root())
        {
            return Ok(None);
        }
        if !tools.has_skill(name) {
            // A name removed by this refresh was known a moment ago: fail closed
            // instead of sending the raw slash prompt without its skill.
            if removed.iter().any(|gone| gone == name) {
                let name = crate::mcp::protocol::sanitize_line(name, 64);
                return Ok(Some(SlashSkill::Failed(format!("Unknown skill: {name}"))));
            }
            return Ok(None);
        }
        // The skill cache is per endpoint and model, so select the current
        // scope before the context answers whether the skill is already loaded.
        tools
            .context
            .borrow_mut()
            .set_scope(self.endpoint.as_str(), &self.model);
        match tools.load_skill(name, &[]) {
            Ok(Some(instructions)) => {
                let observation = context::Observation::capture(
                    tools,
                    "load_skill",
                    &json!({"name": name}),
                    false,
                    None,
                    tools.revision().load(std::sync::atomic::Ordering::SeqCst),
                    "",
                    false,
                );
                // Responses marks this guidance with an explicit input message
                // type so remote compaction keeps ordinary user text but drops
                // the body: the cache clears at the same boundary and a later
                // invocation reloads the skill once. Chat Completions compacts
                // locally, so the plain user item is enough.
                let item = match self.api {
                    Api::Responses => json!({
                        "type": "message",
                        "role": "user",
                        "content": instructions
                    }),
                    Api::ChatCompletions => json!({"role": "user", "content": instructions}),
                };
                tools.context.borrow_mut().ingest_passive(
                    &Message::Exchange {
                        endpoint: self.endpoint.to_string(),
                        model: self.model.clone(),
                        items: vec![item],
                    },
                    std::slice::from_ref(&observation),
                )?;
                Ok(Some(SlashSkill::Loaded))
            }
            Ok(None) => Ok(Some(SlashSkill::Cached)),
            Err(error) => Ok(Some(SlashSkill::Failed(
                crate::mcp::protocol::sanitize_line(&error, 200),
            ))),
        }
    }

    fn run_turn(
        &mut self,
        incoming: &[Message],
        tools: &Tools,
        commit: &mut TurnCommit,
        mut emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        mut progress: impl FnMut(Progress) -> Result<()>,
        mut on_intermediate: impl FnMut(RequestKind, Usage, u64) -> Result<()>,
    ) -> Result<Reply> {
        // Fresh discovery runs on the worker thread before every user turn; the
        // removed names let a stale slash invocation fail closed.
        let mut removed_skills = tools.refresh_skills()?;
        // Freeze the MCP catalog once per turn: descriptors, dispatch and
        // observations read the same snapshot, including across retries.
        tools.freeze_mcp();
        let mut prepared = self.prepare_request(tools)?;
        let initial_swap = apply_pending_client(self, tools, &mut prepared)?;
        let mut pre_compacted = false;
        if (initial_swap && self.needs_compaction(tools, &prepared.body))
            || self.policy.due(tools.context.borrow().window)
        {
            run_compact(
                self,
                tools,
                &prepared,
                CompactTrigger::Auto,
                &mut progress,
                &mut on_intermediate,
                &mut emit,
            )
            .map_err(|error| anyhow::anyhow!("Automatic context compaction failed: {error:#}"))?;
            commit.pending_checkpoint = true;
            pre_compacted = true;
        }
        // A guideline edited between turns replaces the copy from the initial
        // context. The prefix stays byte-identical, so prompt caching holds.
        if let Some(update) = tools.refresh_guide()? {
            archive_exchange(
                self,
                tools,
                vec![json!({"role":"user","content":update})],
                &[],
            )?;
        }
        // Only external updates to MEMORY.md (e.g. from another session in the
        // same cwd) trigger an update block; self-writes update memory_seen directly.
        if let Some(update) = tools.refresh_memory()? {
            archive_exchange(
                self,
                tools,
                vec![json!({"role":"user","content":update})],
                &[],
            )?;
        }
        for message in incoming {
            if let Message::User { text, .. } = message
                && let Some(name) = crate::chat::skill_name(text)
                && let Some(outcome) = self.apply_slash_skill(tools, name, &removed_skills)?
            {
                emit_slash_skill(&mut progress, name, &outcome)?;
                if let SlashSkill::Failed(error) = outcome {
                    bail!("Failed to load skill {name}: {error}");
                }
            }
            tools.context.borrow_mut().ingest(message, &[])?;
        }
        if let Some(member) = &tools.member
            && let Some(mail) = member.mail(false, false)?
        {
            record_mail_event(self, tools, mail, &mut progress)?;
        }
        let mut continuation = false;
        let mut nudges = 0;
        'rounds: loop {
            if tools.cancelled() {
                bail!("Stopped by user");
            }
            let swapped = apply_pending_client(self, tools, &mut prepared)?;
            // Reconcile before the next provider request; a revocation retires
            // aliases immediately even while an older prefix is in flight.
            tools.reconcile_mcp();
            prepared.body[prepared.key]
                .as_array_mut()
                .unwrap()
                .truncate(prepared.prefix);
            let mut compacted_this_round = if swapped {
                pre_compacted = false;
                false
            } else {
                std::mem::take(&mut pre_compacted)
            };
            if (swapped && self.needs_compaction(tools, &prepared.body))
                || (continuation && self.policy.due(tools.context.borrow().window))
            {
                run_compact(
                    self,
                    tools,
                    &prepared,
                    CompactTrigger::Auto,
                    &mut progress,
                    &mut on_intermediate,
                    &mut emit,
                )
                .map_err(|error| {
                    anyhow::anyhow!("Automatic context compaction failed: {error:#}")
                })?;
                commit.pending_checkpoint = true;
                compacted_this_round = true;
            }
            let is_continuation = continuation;
            continuation = true;
            let initial_steers = tools.take_steers();
            if !initial_steers.is_empty() {
                deliver_steers_for(
                    self,
                    tools,
                    initial_steers,
                    None,
                    false,
                    &mut removed_skills,
                    &mut progress,
                )?;
                commit.checkpoint(tools)?;
                prepared.refresh_catalog(self.api, tools)?;
            }
            if ingest_notifications(tools)? {
                removed_skills.extend(tools.refresh_skills()?);
                prepared.refresh_catalog(self.api, tools)?;
            }
            let projection_result =
                tools
                    .context
                    .borrow_mut()
                    .project(self, tools, &mut prepared.body);
            let projection = match projection_result {
                Ok(projection) => projection,
                Err(error)
                    if (swapped || is_continuation)
                        && !compacted_this_round
                        && compact::is_context_overflow(&error)
                        && tools.context.borrow().has_compactable_history_for(self) =>
                {
                    prepared.body[prepared.key]
                        .as_array_mut()
                        .unwrap()
                        .truncate(prepared.prefix);
                    run_compact(
                        self,
                        tools,
                        &prepared,
                        CompactTrigger::Auto,
                        &mut progress,
                        &mut on_intermediate,
                        &mut emit,
                    )
                    .map_err(|compact_error| {
                        anyhow::anyhow!("Automatic context compaction failed: {compact_error:#}")
                    })?;
                    commit.pending_checkpoint = true;
                    compacted_this_round = true;
                    prepared.body[prepared.key]
                        .as_array_mut()
                        .unwrap()
                        .truncate(prepared.prefix);
                    tools
                        .context
                        .borrow_mut()
                        .project(self, tools, &mut prepared.body)?
                }
                Err(error) => return Err(error),
            };
            if projection.evicted
                && !compacted_this_round
                && tools.context.borrow().has_compactable_history_for(self)
            {
                prepared.body[prepared.key]
                    .as_array_mut()
                    .unwrap()
                    .truncate(prepared.prefix);
                run_compact(
                    self,
                    tools,
                    &prepared,
                    CompactTrigger::Auto,
                    &mut progress,
                    &mut on_intermediate,
                    &mut emit,
                )
                .map_err(|error| {
                    anyhow::anyhow!("Automatic context compaction failed: {error:#}")
                })?;
                commit.pending_checkpoint = true;
                compacted_this_round = true;
                prepared.body[prepared.key]
                    .as_array_mut()
                    .unwrap()
                    .truncate(prepared.prefix);
                tools
                    .context
                    .borrow_mut()
                    .project(self, tools, &mut prepared.body)?;
            }
            let mut retries = 0;
            let (mut reply, calls) = loop {
                if let Some(member) = &tools.member {
                    member.check()?;
                }
                // Discard incomplete tool arguments before replaying the same request.
                let mut calls = Calls::default();
                tools.reconcile_mcp();
                tools.begin_request();
                // Each request already includes the projected history and tool results.
                let result = self.request_once(
                    &mut prepared.body,
                    prepared.mode,
                    &mut calls,
                    &mut emit,
                    &mut progress,
                    &tools.cancel,
                );
                match result {
                    Ok(reply) => break (reply, calls),
                    Err(error) => {
                        if !compacted_this_round
                            && compact::overflow(&error)
                            && tools.context.borrow().has_compactable_history_for(self)
                        {
                            prepared.body[prepared.key]
                                .as_array_mut()
                                .unwrap()
                                .truncate(prepared.prefix);
                            run_compact(
                                self,
                                tools,
                                &prepared,
                                CompactTrigger::Auto,
                                &mut progress,
                                &mut on_intermediate,
                                &mut emit,
                            )
                            .map_err(|compact_error| {
                                anyhow::anyhow!(
                                    "Automatic context compaction failed: {compact_error:#}"
                                )
                            })?;
                            commit.pending_checkpoint = true;
                            compacted_this_round = true;
                            prepared.body[prepared.key]
                                .as_array_mut()
                                .unwrap()
                                .truncate(prepared.prefix);
                            tools
                                .context
                                .borrow_mut()
                                .project(self, tools, &mut prepared.body)?;
                            retries = 0;
                            continue;
                        }
                        // An empty reply leaves the turn unfinished. Ask once more
                        // before failing it, then keep the provider error.
                        if nudges < EMPTY_REPLY_NUDGES && retry::empty_reply(&error) {
                            nudges += 1;
                            archive_exchange(
                                self,
                                tools,
                                vec![json!({"role":"user","content":EMPTY_REPLY_NUDGE})],
                                &[],
                            )?;
                            continue 'rounds;
                        }
                        let retryable = retry::delay(&error, retries);
                        let delay = retryable.filter(|_| retries < prepared.limit);
                        let Some(delay) = delay else {
                            if retryable.is_some() {
                                commit.transient_error = true;
                            }
                            if retries == 0 {
                                return Err(error);
                            }
                            let label = if retries == 1 { "retry" } else { "retries" };
                            bail!("Request failed after {retries} {label}\n{error:#}");
                        };
                        retries += 1;
                        progress(Progress::Retrying(format!(
                            "Retry {retries}/{} · {}s delay · {error}",
                            prepared.limit,
                            delay.as_secs()
                        )))?;
                        let start = std::time::Instant::now();
                        while let Some(left) = delay.checked_sub(start.elapsed()) {
                            ensure!(!tools.cancelled(), "Stopped by user");
                            if tools.has_pending_client() {
                                continue 'rounds;
                            }
                            std::thread::sleep(left.min(Duration::from_millis(25)));
                        }
                    }
                }
            };
            tools.context.borrow_mut().acknowledge();
            if tools.cancelled() {
                bail!("Stopped by user");
            }
            let (estimate, request_cost) = {
                let context = tools.context.borrow();
                (context.estimate.unwrap_or(0), context.last_request_cost)
            };
            tools.context.borrow_mut().window.observe_calibrated(
                &reply,
                estimate,
                request_cost,
                prepared.scope_hash,
            );
            let pending = calls.pending();
            if pending {
                on_intermediate(
                    RequestKind::Conversation,
                    reply.usage,
                    reply.estimated_output(),
                )?;
                let mut round = json!({prepared.key: []});
                let observations = calls.run(
                    self.api,
                    tools,
                    &mut round,
                    &reply.text,
                    prepared.parallel,
                    &mut progress,
                )?;
                tools
                    .context
                    .borrow_mut()
                    .window
                    .add_outputs(&round[prepared.key], prepared.scope_hash);
                archive_exchange(
                    self,
                    tools,
                    std::mem::take(round[prepared.key].as_array_mut().unwrap()),
                    &observations,
                )?;
                commit.checkpoint(tools)?;
                if let Some(member) = &tools.member
                    && let Some(mail) = member.mail(false, false)?
                {
                    record_mail_event(self, tools, mail, &mut progress)?;
                }
                let steered = tools.take_steers();
                if !steered.is_empty() {
                    deliver_steers_for(
                        self,
                        tools,
                        steered,
                        None,
                        true,
                        &mut removed_skills,
                        &mut progress,
                    )?;
                    commit.checkpoint(tools)?;
                    prepared.refresh_catalog(self.api, tools)?;
                }
                continue;
            }
            // Deliver mail and pending steers at complete protocol boundaries,
            // never between a call and its output. Root ends its turn naturally
            // and wakes automatically on incoming mail; subagents collect active
            // child results before returning to their invoker.
            let commit_intermediate =
                |progress: &mut dyn FnMut(Progress) -> Result<()>,
                 on_intermediate: &mut dyn FnMut(RequestKind, Usage, u64) -> Result<()>|
                 -> Result<()> {
                    on_intermediate(
                        RequestKind::Conversation,
                        reply.usage,
                        reply.estimated_output(),
                    )?;
                    tools
                        .context
                        .borrow_mut()
                        .ingest(&Message::Assistant(reply.text.clone()), &[])?;
                    if !reply.text.trim().is_empty() {
                        progress(Progress::Commentary(reply.text.clone()))?;
                    }
                    Ok(())
                };
            let mut reply_committed = false;
            let mut mail = match &tools.member {
                Some(member) => member.mail(false, false)?,
                None => None,
            };
            let mut steered = tools.take_steers();
            if mail.is_none()
                && steered.is_empty()
                && let Some(member) = &tools.member
                && !member.is_root()
            {
                if member.has_active_children() {
                    commit_intermediate(&mut progress, &mut on_intermediate)?;
                    commit.checkpoint(tools)?;
                    reply_committed = true;
                }
                loop {
                    mail = member.mail(true, true)?;
                    if mail.is_some() {
                        break;
                    }
                    steered = tools.take_steers();
                    if !steered.is_empty() || !member.has_active_children() {
                        break;
                    }
                }
            }
            if let Some(mail) = mail {
                if !reply_committed {
                    commit_intermediate(&mut progress, &mut on_intermediate)?;
                    commit.checkpoint(tools)?;
                }
                record_mail_event(self, tools, mail, &mut progress)?;
                steered.extend(tools.take_steers());
                if !steered.is_empty() {
                    deliver_steers_for(
                        self,
                        tools,
                        steered,
                        None,
                        false,
                        &mut removed_skills,
                        &mut progress,
                    )?;
                    commit.checkpoint(tools)?;
                    prepared.refresh_catalog(self.api, tools)?;
                }
            } else {
                if steered.is_empty() {
                    steered = tools.finish_if_idle();
                } else {
                    steered.extend(tools.take_steers());
                }
                if !steered.is_empty() {
                    ensure!(!tools.cancelled(), "Stopped by user");
                    if !reply_committed {
                        on_intermediate(
                            RequestKind::Conversation,
                            reply.usage,
                            reply.estimated_output(),
                        )?;
                    }
                    deliver_steers_for(
                        self,
                        tools,
                        steered,
                        (!reply_committed).then_some(&reply),
                        false,
                        &mut removed_skills,
                        &mut progress,
                    )?;
                    commit.checkpoint(tools)?;
                    prepared.refresh_catalog(self.api, tools)?;
                } else {
                    ensure!(!tools.cancelled(), "Stopped by user");
                    if !reply_committed {
                        tools
                            .context
                            .borrow_mut()
                            .ingest(&Message::Assistant(reply.text.clone()), &[])?;
                        let post_swap = apply_pending_client(self, tools, &mut prepared)?;
                        if post_swap {
                            reply.effort = None;
                        }
                        let should_compact = if post_swap {
                            self.needs_compaction(tools, &prepared.body)
                        } else {
                            self.policy.due(tools.context.borrow().window)
                        };
                        if should_compact {
                            prepared.body[prepared.key]
                                .as_array_mut()
                                .unwrap()
                                .truncate(prepared.prefix);
                            commit.checkpoint(tools)?;
                            progress(Progress::AnswerReady {
                                text: reply.text.clone(),
                                usage: reply.usage,
                                estimate: crate::usage::Estimate::fallback(
                                    reply.usage,
                                    Some(estimate),
                                    reply.estimated_output(),
                                    Duration::ZERO,
                                ),
                            })?;
                            // Optional maintenance must not discard the completed answer.
                            if let Err(error) = run_compact(
                                self,
                                tools,
                                &prepared,
                                CompactTrigger::PostTurn,
                                &mut progress,
                                &mut on_intermediate,
                                &mut emit,
                            ) && !tools.cancelled()
                            {
                                progress(Progress::CompactionFailed(format!("{error:#}")))?;
                            }
                            tools.context.borrow_mut().estimate = Some(estimate);
                        }
                    }
                    return Ok(reply);
                }
            }
        }
    }

    fn request_once(
        &self,
        body: &mut Value,
        mode: Tristate,
        calls: &mut Calls,
        emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        progress: impl FnMut(Progress) -> Result<()>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Reply> {
        let session = http::Session::new(&self.runtime, cancel);
        let result = self.request_inner(body, mode, calls, emit, progress, &session);
        // The stream and JSON parsers wrap reader errors as retryable failures.
        // Never retry a user cancellation.
        session.check()?;
        result
    }

    fn request_inner(
        &self,
        body: &mut Value,
        mode: Tristate,
        calls: &mut Calls,
        emit: impl FnMut(&str, Usage, u64) -> Result<()>,
        progress: impl FnMut(Progress) -> Result<()>,
        session: &http::Session<'_>,
    ) -> Result<Reply> {
        let response = loop {
            let response = session.wait(self.post(body))??;
            let status = response.status();
            if status.is_success() {
                break response;
            }
            let after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let raw = session.wait(response.text())?.unwrap_or_default();
            let error = serde_json::from_str::<Value>(&raw).unwrap_or_default();
            let message = http_error_message(&raw, &error, "Request failed");
            if error["error"]["code"] == "context_length_exceeded" {
                bail!("HTTP {status}: context_length_exceeded: {message}");
            }
            if retry::status(status.as_u16()) {
                return Err(retry::failure(
                    format!("HTTP {status}: {message}"),
                    after.as_deref(),
                ));
            }
            // Compatible endpoints may reject optional protocol fields.
            let reason = format!("{} {message}", error["error"]["param"]).to_lowercase();
            if matches!(status.as_u16(), 400 | 422)
                && ["prompt_cache_key", "parallel_tool_calls"]
                    .into_iter()
                    .any(|key| {
                        reason.contains(key)
                            && !self
                                .settings
                                .advanced
                                .as_ref()
                                .is_some_and(|a| a.extra_params.contains_key(key))
                            && body.as_object_mut().unwrap().remove(key).is_some()
                    })
            {
                continue;
            }
            if matches!(status.as_u16(), 400 | 422)
                && (reason.contains("tool_choice") || reason.contains("tool choice"))
                && body.get("tool_choice") == Some(&json!("none"))
                && body
                    .as_object_mut()
                    .unwrap()
                    .remove("tool_choice")
                    .is_some()
            {
                continue;
            }
            if matches!(status.as_u16(), 400 | 422) && body.get("stream").is_some() {
                if reason.contains("stream_options")
                    && body
                        .as_object_mut()
                        .unwrap()
                        .remove("stream_options")
                        .is_some()
                {
                    continue;
                }
                let rejects_stream = reason
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| matches!(word, "stream" | "streaming"));
                if mode == Tristate::Auto && rejects_stream {
                    let params = body.as_object_mut().unwrap();
                    params.remove("stream");
                    params.remove("stream_options");
                    continue;
                }
            }
            bail!("HTTP {status}: {message}");
        };
        // Some compatible endpoints ignore stream=true or omit Content-Type.
        let mut reader = BufReader::new(session.reader(response));
        while let Some(byte) = reader.fill_buf()?.first() {
            if !byte.is_ascii_whitespace() {
                break;
            }
            reader.consume(1);
        }
        if body.get("stream").is_some() && !matches!(reader.fill_buf()?.first(), Some(b'{' | b'['))
        {
            let mut reply = stream::read_with_calls(reader, self.api, calls, emit, progress)?;
            reply.effort = reply.effort.or_else(|| self.effort.clone());
            return Ok(reply);
        }
        let body: Value = serde_json::from_reader(reader)?;
        if retry::provider_error(&body["error"]) {
            return Err(retry::failure(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or("Provider error")
                    .to_owned(),
                None,
            ));
        }
        calls.collect(self.api, &body);
        Ok(Reply {
            estimate: Default::default(),
            text: self.api.reply_text(&body, calls.pending())?,
            usage: Usage::parse(&body["usage"]),
            effort: body["reasoning"]["effort"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| self.effort.clone()),
        })
    }

    async fn post(&self, body: &Value) -> reqwest::Result<reqwest::Response> {
        let mut headers = self.headers.clone();
        if !headers.contains_key(reqwest::header::USER_AGENT) {
            headers.insert(
                reqwest::header::USER_AGENT,
                HeaderValue::from_static(USER_AGENT),
            );
        }
        if !headers.contains_key(reqwest::header::ACCEPT) {
            let accept = if body.get("stream").and_then(Value::as_bool) == Some(true) {
                "text/event-stream"
            } else {
                "application/json"
            };
            headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static(accept));
        }
        let mut request = self.http.post(self.endpoint.clone()).headers(headers);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        request.json(body).send().await
    }
}

pub(super) fn http_error_message<'a>(raw: &'a str, error: &'a Value, fallback: &'a str) -> &'a str {
    error["error"]["message"]
        .as_str()
        .or_else(|| error["message"].as_str())
        .or_else(|| error["error"].as_str())
        .or_else(|| error["detail"].as_str())
        .or_else(|| (error.is_null() && !raw.trim_start().starts_with('<')).then_some(raw.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
}

struct PreparedTurn {
    body: Value,
    mode: Tristate,
    system: bool,
    extra_instructions: Option<String>,
    parallel: bool,
    limit: u32,
    key: &'static str,
    prefix: usize,
    scope_hash: u64,
}

impl PreparedTurn {
    // Set instructions and tool definitions once initially and again after a
    // steer refreshes the catalog (byte-identical when unchanged).
    fn refresh_catalog(&mut self, api: Api, tools: &Tools) -> Result<()> {
        let prompt = tools.instructions();
        if self.system {
            match api {
                Api::ChatCompletions => {
                    let messages = self.body["messages"]
                        .as_array_mut()
                        .context("Expected messages")?;
                    if messages
                        .first()
                        .is_some_and(|message| message["role"] == "system")
                    {
                        messages[0]["content"] = json!(prompt);
                    } else {
                        messages.insert(0, json!({"role":"system","content":prompt}));
                    }
                }
                Api::Responses => {
                    let rendered = match &self.extra_instructions {
                        Some(extra) => format!("{prompt}\n\n{extra}"),
                        None => prompt.clone(),
                    };
                    self.body["instructions"] = json!(rendered);
                }
            }
        }
        self.body["tools"] =
            calls::definitions(api, tools, (!self.system).then_some(prompt.as_str()));
        Ok(())
    }
}

struct TurnCommit {
    start: usize,
    window: compact::Window,
    pending_checkpoint: bool,
    transient_error: bool,
}

impl TurnCommit {
    fn new(tools: &Tools) -> Self {
        let context = tools.context.borrow();
        Self {
            start: context.len(),
            window: context.window,
            pending_checkpoint: false,
            transient_error: false,
        }
    }

    fn checkpoint(&mut self, tools: &Tools) -> Result<()> {
        let mut context = tools.context.borrow_mut();
        context.persist(self.start)?;
        self.start = context.len();
        self.window = context.window;
        self.pending_checkpoint = false;
        self.transient_error = false;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CompactTrigger {
    Auto,
    PostTurn,
    Manual,
}

fn run_compact(
    active: &Llm,
    tools: &Tools,
    prepared: &PreparedTurn,
    trigger: CompactTrigger,
    progress: &mut dyn FnMut(Progress) -> Result<()>,
    usage: &mut dyn FnMut(RequestKind, Usage, u64) -> Result<()>,
    live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
) -> Result<()> {
    let target = compact::Rewrite {
        base: &prepared.body,
        prefix: prepared.prefix,
        mode: prepared.mode,
        post_turn: matches!(trigger, CompactTrigger::PostTurn),
        manual: matches!(trigger, CompactTrigger::Manual),
    };
    active.auto_compact(
        tools,
        &target,
        progress,
        &mut |reported, output| usage(RequestKind::Compaction, reported, output),
        live,
    )
}

fn archive_exchange(
    active: &Llm,
    tools: &Tools,
    items: Vec<Value>,
    observations: &[context::Observation],
) -> Result<usize> {
    tools.context.borrow_mut().ingest(
        &Message::Exchange {
            endpoint: active.endpoint.to_string(),
            model: active.model.clone(),
            items,
        },
        observations,
    )
}

fn record_mail_event(
    active: &Llm,
    tools: &Tools,
    mail: crate::team::Mail,
    progress: &mut dyn FnMut(Progress) -> Result<()>,
) -> Result<()> {
    tools.context.borrow_mut().ingest_durable(
        &Message::Exchange {
            endpoint: active.endpoint.to_string(),
            model: active.model.clone(),
            items: vec![
                json!({"role":"user","content":tools::tagged_block(tools::MAIL_TAG, &mail.text)}),
            ],
        },
        &[],
    )?;
    let event = if mail.completed {
        Progress::Completed(mail.summary)
    } else {
        Progress::Received(mail.summary)
    };
    progress(event)
}

fn deliver_steers_for(
    active: &Llm,
    tools: &Tools,
    steers: Vec<tools::Steer>,
    reply: Option<&Reply>,
    keep_pending: bool,
    removed_skills: &mut Vec<String>,
    progress: &mut dyn FnMut(Progress) -> Result<()>,
) -> Result<()> {
    ensure!(!tools.cancelled(), "Stopped by user");
    // A steer is user input too: discover again before its slash token
    // or skill body is resolved, and fail closed for just-removed names.
    removed_skills.extend(tools.refresh_skills()?);
    let mut ids = Vec::with_capacity(steers.len());
    let mut prompts = Vec::with_capacity(steers.len());
    for steer in steers {
        ids.push(steer.id);
        prompts.push(steer.prompt);
    }
    let mut images = Vec::new();
    for prompt in &prompts {
        for path in &prompt.images {
            images.push(
                Image::from_bytes(&std::fs::read(path)?)
                    .with_context(|| format!("Failed to load {}", path.display()))?,
            );
        }
    }
    // Inspect each steer before combining so only a prompt that opens
    // with a skill name loads, never a later line or concatenation.
    let skill_names: Vec<String> = prompts
        .iter()
        .filter_map(|prompt| crate::chat::skill_name(&prompt.text))
        .map(str::to_owned)
        .collect();
    let combined = crate::chat::Prompt::combine(prompts);
    ensure!(!tools.cancelled(), "Stopped by user");
    let ui_reply = {
        let mut context = tools.context.borrow_mut();
        if let Some(reply) = reply {
            context.ingest(&Message::Assistant(reply.text.clone()), &[])?;
            (!reply.text.is_empty()).then(|| reply.text.clone())
        } else {
            None
        }
    };
    let mut outcomes = Vec::with_capacity(skill_names.len());
    for name in skill_names {
        if let Some(outcome) = active.apply_slash_skill(tools, &name, removed_skills.as_slice())? {
            outcomes.push((name, outcome));
        }
    }
    // An unreadable skill fails the turn before the steer is committed,
    // so the raw slash prompt never reaches the provider alone.
    for (name, outcome) in &outcomes {
        if let SlashSkill::Failed(error) = outcome {
            emit_slash_skill(&mut *progress, name, outcome)?;
            bail!("Failed to load skill {name}: {error}");
        }
    }
    tools.context.borrow_mut().ingest_with(
        &Message::User {
            text: combined.text,
            images,
        },
        &[],
        keep_pending,
    )?;
    progress(Progress::Steered {
        reply: ui_reply,
        ids,
    })?;
    // Report after Steered so a finished answer is never re-committed.
    for (name, outcome) in &outcomes {
        emit_slash_skill(&mut *progress, name, outcome)?;
    }
    Ok(())
}

impl Llm {
    pub(crate) fn apply_pending(&mut self, tools: &Tools) -> bool {
        let Some(next) = tools.take_pending_client() else {
            return false;
        };
        let scope_changed = (self.endpoint.as_str(), self.model.as_str())
            != (next.endpoint.as_str(), next.model.as_str());
        *self = next;
        if scope_changed {
            tools.context.borrow_mut().clear_pending();
        }
        true
    }
}

fn apply_pending_client(
    active: &mut Llm,
    tools: &Tools,
    prepared: &mut PreparedTurn,
) -> Result<bool> {
    if !active.apply_pending(tools) {
        return Ok(false);
    }
    *prepared = active.prepare_request(tools)?;
    Ok(true)
}

/// Applies `advanced.temperature`, `advanced.top_p` and `advanced.extra_params`.
/// Extra parameters are merged last so a model file can override the defaults it
/// does not like. `messages`, `input`, `model` and `stream` belong to the protocol layer
/// and are never overridden.
fn apply_advanced(body: &mut Value, settings: &ModelSettings) {
    let Some(advanced) = settings.advanced.as_ref() else {
        return;
    };
    if let Some(temperature) = advanced.temperature {
        body["temperature"] = narrow(temperature);
    }
    if let Some(top_p) = advanced.top_p {
        body["top_p"] = narrow(top_p);
    }
    for (key, value) in &advanced.extra_params {
        if matches!(key.as_str(), "messages" | "input" | "model" | "stream") {
            continue;
        }
        if let Ok(value) = serde_json::to_value(value) {
            body[key.as_str()] = value;
        }
    }
}

/// Headers configured on the provider, ready to be put on the wire. Per-model
/// `advanced.headers` are merged on top, so the model side wins.
///
/// A resolved API key is authoritative: a configured `Authorization` header is
/// dropped (case-insensitively) so exactly one header reaches the server.
fn custom_headers(
    provider: &Provider,
    settings: &ModelSettings,
    key_resolved: bool,
) -> Result<HeaderMap> {
    let mut merged = provider.headers.clone();
    if let Some(advanced) = settings.advanced.as_ref() {
        for (name, value) in &advanced.headers {
            // Model-side headers replace a provider header with the same name
            // regardless of casing, so the winner is deterministic.
            if let Some(existing) = merged
                .keys()
                .find(|existing| existing.eq_ignore_ascii_case(name))
                .cloned()
            {
                merged.remove(&existing);
            }
            merged.insert(name.clone(), value.clone());
        }
    }
    let mut headers = HeaderMap::new();
    for (name, value) in &merged {
        if key_resolved && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("Invalid header name: {name}"))?;
        let value = HeaderValue::from_str(value)
            .with_context(|| format!("Invalid value for header {name}"))?;
        headers.insert(name, value);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Advanced, Thinking, Tristate};
    use tiny_http::{Response, Server};

    fn exchange(api: &str, path: &str, reply: Value) -> Value {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "base_url":format!("http://{}/v1/", server.server_addr()),
            "api":api,"models":["test"],"settings":{"test":{"reasoning_effort":"medium"}}
        }))
        .unwrap();
        let mut client = Llm::new(&provider, "test").unwrap();
        client.key = Some("test-key".into());
        let worker = std::thread::spawn(move || {
            client.complete(&[
                Message::User {
                    text: "start".into(),
                    images: vec![],
                },
                Message::Assistant("reply".into()),
                Message::User {
                    text: "look".into(),
                    images: vec![
                        Image::from_bytes(b"GIF89a").unwrap(),
                        Image::from_bytes(&[255, 216, 255]).unwrap(),
                    ],
                },
            ])
        });
        let mut req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(req.url(), path);
        assert_eq!(req.method().as_str(), "POST");
        assert!(
            req.headers()
                .iter()
                .any(|h| h.field.equiv("Authorization") && h.value.as_str() == "Bearer test-key")
        );
        let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        req.respond(Response::from_string(reply.to_string()))
            .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "one\ntwo");
        assert_eq!(body["model"], "test");
        if api == "chat-completions" {
            assert_eq!(body["reasoning_effort"], "medium");
        }
        body
    }

    #[test]
    fn chat_completions() {
        let body = exchange(
            "chat-completions",
            "/v1/chat/completions",
            json!({
                "choices":[{"message":{"content":"one\ntwo"}}]
            }),
        );
        assert_eq!(
            body["messages"][3],
            json!({"role":"assistant","content":"reply"})
        );
        assert_eq!(
            body["messages"][4]["content"],
            json!([
                {"type":"text","text":"look"},
                {"type":"image_url","image_url":{"url":"data:image/gif;base64,R0lGODlh"}},
                {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/"}}
            ])
        );
    }

    #[test]
    fn responses() {
        let body = exchange(
            "responses",
            "/v1/responses",
            json!({
                "status":"completed","output":[{"type":"reasoning"},{"type":"message","content":[
                    {"type":"output_text","text":"one"},{"type":"output_text","text":"two"}
                ]}]
            }),
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(
            body["input"][2],
            json!({"role":"assistant","content":"reply"})
        );
        assert_eq!(
            body["input"][3]["content"],
            json!([
                {"type":"input_text","text":"look"},
                {"type":"input_image","image_url":"data:image/gif;base64,R0lGODlh"},
                {"type":"input_image","image_url":"data:image/jpeg;base64,/9j/"}
            ])
        );
    }

    fn bare_provider() -> Provider {
        Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: "http://127.0.0.1:1/v1/".into(),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn replay_is_scoped_to_the_original_endpoint_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut client = Llm::new(&bare_provider(), "test").unwrap();
        let history = vec![
            Message::User {
                text: "Request".into(),
                images: vec![],
            },
            Message::Exchange {
                endpoint: client.endpoint.to_string(),
                model: client.model.clone(),
                items: vec![
                    json!({
                        "role": "assistant",
                        "content": "Checking note",
                        "reasoning_content": "secret-chain-of-thought",
                        "tool_calls": [{
                            "id": "call-a",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": "{\"path\":\"note.txt\"}"
                            }
                        }]
                    }),
                    json!({
                        "role": "tool",
                        "tool_call_id": "call-a",
                        "content": "note-payload-99"
                    }),
                ],
            },
            Message::Assistant("Summary".into()),
        ];
        for message in &history {
            tools.context.borrow_mut().ingest(message, &[]).unwrap();
        }
        let projected = |client: &Llm| {
            let mut body = client.request(&tools).unwrap();
            tools
                .context
                .borrow_mut()
                .project(client, &tools, &mut body)
                .unwrap();
            body
        };
        let original = projected(&client);
        assert_eq!(original["messages"][2]["tool_calls"][0]["id"], "call-a");
        assert_eq!(
            original["messages"][2]["reasoning_content"],
            "secret-chain-of-thought"
        );
        assert_eq!(original["messages"][3]["role"], "tool");
        assert_eq!(original["messages"][3]["tool_call_id"], "call-a");
        assert_eq!(original["messages"][3]["content"], "note-payload-99");
        assert_eq!(original["messages"][4]["content"], "Summary");

        client.model = "other".into();
        let switched = projected(&client);
        let switched_json = switched["messages"].to_string();
        assert_eq!(switched["messages"].as_array().unwrap().len(), 5);
        assert!(!switched_json.contains("turn_handoff"));
        assert!(!switched_json.contains("reasoning_content"));
        assert!(!switched_json.contains("secret-chain-of-thought"));
        assert_eq!(switched["messages"][2]["tool_calls"][0]["id"], "call-a");
        assert_eq!(switched["messages"][2]["content"], "Checking note");
        assert_eq!(switched["messages"][3]["role"], "tool");
        assert_eq!(switched["messages"][3]["tool_call_id"], "call-a");
        assert_eq!(switched["messages"][3]["content"], "note-payload-99");
        assert_eq!(switched["messages"][4]["content"], "Summary");

        client.model = "test".into();
        client.endpoint = Url::parse("https://example.org/v1/chat/completions").unwrap();
        assert_eq!(projected(&client)["messages"], switched["messages"]);
    }

    #[test]
    fn explicit_cache_settings_override_defaults_and_protect_responses_input() {
        let settings: ModelSettings = serde_json::from_value(json!({
            "capabilities":{"prompt_caching":"enabled"},
            "advanced":{"extra_params":{
                "prompt_cache_key":"custom","prompt_cache_retention":"in-memory","input":"replace"
            }}
        }))
        .unwrap();
        let body = body_with(settings, Api::Responses, "/v1/responses");
        assert_eq!(body["prompt_cache_key"], "custom");
        assert_eq!(body["prompt_cache_retention"], "in-memory");
        assert_eq!(body["input"], json!([{"role":"user","content":"hi"}]));
    }

    #[test]
    fn retry_policy_respects_status_and_retry_after() {
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(retry::status(code));
        }
        for code in [400, 401, 403, 404, 422] {
            assert!(!retry::status(code));
        }
        let error = retry::failure("busy".into(), Some("10"));
        assert_eq!(retry::delay(&error, 0), Some(Duration::from_secs(10)));
        let error = retry::failure("busy".into(), None);
        for (index, seconds) in [1, 2, 4].into_iter().enumerate() {
            let delay = retry::delay(&error, index as u32).unwrap();
            let base = Duration::from_secs(seconds);
            assert!((base..base + Duration::from_millis(500)).contains(&delay));
        }
    }

    #[test]
    fn retry_limit_reports_last_error_and_skips_permanent_errors() {
        for (limit, status, expected) in [(1, 429, 2), (0, 503, 1), (3, 401, 1)] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let mut provider = bare_provider();
            provider.base_url = format!("http://{}/v1", server.server_addr());
            provider.settings.insert(
                "test".into(),
                ModelSettings {
                    advanced: Some(Advanced {
                        max_retries: Some(limit),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            let worker =
                std::thread::spawn(move || Llm::new(&provider, "test").unwrap().complete(&[]));
            for index in 1..=expected {
                let req = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                req.respond(
                    Response::from_string(
                        json!({"error":{"message":format!("reason {index}")}}).to_string(),
                    )
                    .with_status_code(status),
                )
                .unwrap();
            }
            drop(server);
            let error = worker.join().unwrap().err().unwrap().to_string();
            assert!(error.contains(&format!("reason {expected}")), "{error}");
            assert_eq!(error.contains("after 1 retry"), expected == 2);
        }
    }

    #[test]
    fn answer_ready_has_already_committed_the_turn() {
        for cancel_compaction in [true, false] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let mut provider = bare_provider();
            provider.base_url = format!("http://{}/v1", server.server_addr());
            let config: Config =
                toml::from_str("model_auto_compact_threshold_percent = 50").unwrap();
            let worker = std::thread::spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let journal = dir.path().join("journal");
                let mut tools = Tools::new(dir.path()).unwrap();
                tools.context.get_mut().attach(&journal).unwrap();
                let client = Llm::new(&provider, "test")
                    .unwrap()
                    .with_compaction(&config);
                let mut answer_ready = false;
                let answer = client
                    .turn(
                        &[Message::User {
                            text: "first task".into(),
                            images: vec![],
                        }],
                        &tools,
                        |_, _| Ok(()),
                        |event| {
                            if let Progress::AnswerReady { .. } = event {
                                answer_ready = true;
                                let mut restored = Tools::new(dir.path())?;
                                restored.context.get_mut().attach(&journal)?;
                                assert_eq!(restored.context.get_mut().len(), 2);
                                let mut body = client.request(&restored)?;
                                restored
                                    .context
                                    .borrow_mut()
                                    .project(&client, &restored, &mut body)?;
                                assert_eq!(body["messages"][2]["content"], "first answer");
                                if cancel_compaction {
                                    tools
                                        .cancel
                                        .store(true, std::sync::atomic::Ordering::Release);
                                }
                            }
                            Ok(())
                        },
                    )
                    .unwrap();
                assert!(answer_ready);
                assert_eq!(answer.text, "first answer");
                let mut restored = Tools::new(dir.path()).unwrap();
                restored.context.get_mut().attach(&journal).unwrap();
                assert_eq!(
                    restored.context.get_mut().len(),
                    if cancel_compaction { 2 } else { 3 }
                );
            });
            let respond = |text, total| {
                server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap()
                    .respond(Response::from_string(
                        json!({
                            "choices": [{"message": {"content": text}}],
                            "usage": {"total_tokens": total}
                        })
                        .to_string(),
                    ))
                    .unwrap();
            };
            respond("first answer", 70_000);
            if !cancel_compaction {
                respond("private summary", 1_000);
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn failed_turn_reports_that_required_compaction_was_rolled_back() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            tools.context.borrow_mut().window.observe(
                &Reply {
                    estimate: Default::default(),
                    text: String::new(),
                    usage: Usage {
                        total: Some(128_000),
                        ..Default::default()
                    },
                    effort: None,
                },
                0,
            );
            let mut events = Vec::new();
            let client = Llm::new(&provider, "test").unwrap();
            let error = client
                .turn(
                    &[],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .err()
                .expect("the turn fails");
            assert!(error.to_string().contains("Request was rejected"));
            assert!(client.policy.due(tools.context.borrow().window));
            assert!(events.iter().any(|event| matches!(
                event,
                Progress::Compacted {
                    post_turn: false,
                    ..
                }
            )));
            assert!(matches!(
                events.last(),
                Some(Progress::CompactionRolledBack)
            ));
        });
        for response in [
            Response::from_string(
                json!({"choices":[{"message":{"content":"private summary"}}]}).to_string(),
            ),
            Response::from_string(json!({"error":{"message":"Request was rejected"}}).to_string())
                .with_status_code(400),
        ] {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
                .respond(response)
                .unwrap();
        }
        worker.join().unwrap();
    }

    #[test]
    fn required_compaction_reports_the_provider_error() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        tools.context.borrow_mut().window.observe(
            &Reply {
                estimate: Default::default(),
                text: String::new(),
                usage: Usage {
                    total: Some(128_000),
                    ..Default::default()
                },
                effort: None,
            },
            0,
        );
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .turn(&[], &tools, |_, _| Ok(()), |_| Ok(()))
        });
        server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
            .respond(
                Response::from_string(
                    json!({"error":{"message":"Summary generation was rejected"}}).to_string(),
                )
                .with_status_code(400),
            )
            .unwrap();
        let error = worker.join().unwrap().err().expect("the turn fails");
        let message = error.to_string();
        assert!(
            message.starts_with("Automatic context compaction failed: "),
            "{message}"
        );
        assert!(
            message.contains("Summary generation was rejected"),
            "{message}"
        );
    }

    #[test]
    fn interrupted_stream_retries_only_the_current_tool_round() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = Llm::new(&provider, "test")
                .unwrap()
                .turn(
                    &[],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });
        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };
        let call = json!({"id":"1","type":"function","function":{"name":"exec","arguments":r#"{"command":"printf x >> runs"}"#}});
        let (req, initial) = receive();
        req.respond(Response::from_string("upstream busy").with_status_code(503))
            .unwrap();
        let (req, replay) = receive();
        assert_eq!(initial, replay);
        req.respond(Response::from_string(
            json!({"choices":[{"message":{"tool_calls":[call]}}]}).to_string(),
        ))
        .unwrap();
        let (req, body) = receive();
        assert_eq!(body["messages"][3]["role"], "tool");
        let delta = json!({"choices":[{"delta":{"content":"partial","tool_calls":[call]}}]});
        req.respond(Response::from_string(format!("data: {delta}\n\n")))
            .unwrap();
        let (req, replay) = receive();
        assert_eq!(body, replay);
        let failure = json!({"error":{"message":"after_output"}});
        req.respond(Response::from_string(format!(
            "data: {delta}\n\ndata: {failure}\n\n"
        )))
        .unwrap();
        let (req, replay) = receive();
        assert_eq!(body, replay);
        req.respond(Response::from_string(
            r#"{"choices":[{"message":{"content":"recovered"}}]}"#,
        ))
        .unwrap();
        let (reply, events) = worker.join().unwrap();
        assert_eq!(reply.text, "recovered");
        assert!(
            matches!(events.first(), Some(Progress::Retrying(message)) if message.contains("upstream busy"))
        );
        assert!(
            matches!(events.last(), Some(Progress::Retrying(message)) if message.starts_with("Retry 2/3") && message.contains("after_output"))
        );
        assert_eq!(std::fs::read(dir.path().join("runs")).unwrap(), b"x");
    }

    #[test]
    fn parallel_argument_deltas_replace_thinking_before_tool_names_arrive() {
        let mut chat = crate::chat::Chat::default();
        chat.waiting = true;
        chat.messages.push(('›', "Edit two files".into()));
        let mut renderer = crate::view::Renderer::default();
        let size = (80, 24);
        assert!(crate::team::strip_ansi(renderer.render(&mut chat, size)).contains("Thinking…"));

        // Stop before either item is complete: execution events cannot mask a missing preview.
        let sse = concat!(
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{\"}\n\n",
        );
        let mut calls = Calls::default();
        let result = stream::read_with_calls(
            sse.as_bytes(),
            Api::Responses,
            &mut calls,
            |_, _, _| Ok(()),
            |progress| {
                chat.progress(progress);
                Ok(())
            },
        );
        assert!(result.is_err() && !calls.pending());
        let frame = crate::team::strip_ansi(renderer.render(&mut chat, size));
        assert_eq!(frame.matches("Calling").count(), 2, "{frame}");
        assert!(!frame.contains("Thinking…"), "{frame}");
    }

    #[test]
    fn parallel_batches_keep_call_order_across_protocols_and_rejected_flags() {
        for api in [Api::ChatCompletions, Api::Responses] {
            for (mode, flag) in [
                (None, None),
                (Some("auto"), None),
                (Some("enabled"), Some(true)),
                (Some("disabled"), Some(false)),
            ] {
                let server = Server::http("127.0.0.1:0").unwrap();
                let mut provider = bare_provider();
                provider.api = api;
                provider.base_url = format!("http://{}/v1", server.server_addr());
                if let Some(mode) = mode {
                    provider.settings.insert(
                        "test".into(),
                        serde_json::from_value(json!({
                            "capabilities":{"parallel_tool_calls":mode}
                        }))
                        .unwrap(),
                    );
                }
                let worker =
                    std::thread::spawn(move || Llm::new(&provider, "test").unwrap().complete(&[]));
                let receive = || {
                    let mut req = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    (req, body)
                };
                let (req, mut first) = receive();
                assert_eq!(
                    first.get("parallel_tool_calls").cloned(),
                    flag.map(Value::from)
                );
                let req = if flag.is_some() {
                    req.respond(Response::from_string(r#"{"error":{"param":"parallel_tool_calls","message":"Unsupported parameter"}}"#).with_status_code(422)).unwrap();
                    first.as_object_mut().unwrap().remove("parallel_tool_calls");
                    let (retry, body) = receive();
                    assert_eq!(body, first);
                    retry
                } else {
                    req
                };
                let calls = ["z", "a"].map(|id| {
                    let args = json!({"path":id}).to_string();
                    match api {
                        Api::ChatCompletions => json!({"type":"function","id":id,"function":{"name":"read","arguments":args}}),
                        Api::Responses => json!({"type":"function_call","call_id":id,"name":"read","arguments":args}),
                    }
                });
                let batch = match api {
                    Api::ChatCompletions => json!({"choices":[{"message":{"tool_calls":calls}}]}),
                    Api::Responses => json!({"output":calls}),
                };
                req.respond(Response::from_string(batch.to_string()))
                    .unwrap();
                let (req, body) = receive();
                assert!(body.get("parallel_tool_calls").is_none());
                let items = body[api.input_key()].as_array().unwrap();
                let id = if api == Api::ChatCompletions {
                    "tool_call_id"
                } else {
                    "call_id"
                };
                assert_eq!(items[items.len() - 2][id], "z");
                assert_eq!(items[items.len() - 1][id], "a");
                req.respond(Response::from_string(json!({"choices":[{"message":{"content":"done"}}],"output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]}).to_string())).unwrap();
                assert_eq!(worker.join().unwrap().unwrap().text, "done");
            }
        }
    }

    #[test]
    fn auto_retries_only_rejected_stream_parameters_and_accepts_regular_json() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let worker = std::thread::spawn(move || Llm::new(&provider, "test").unwrap().complete(&[]));
        for (stream, options, status, response) in [
            (
                true,
                true,
                400,
                r#"{"error":{"message":"Unknown parameter","param":"stream_options"}}"#,
            ),
            (
                true,
                false,
                422,
                r#"{"error":{"message":"Streaming is unsupported"}}"#,
            ),
            (
                false,
                false,
                200,
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
            ),
        ] {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(body["stream"].as_bool(), stream.then_some(true));
            assert_eq!(
                body["stream_options"]["include_usage"].as_bool(),
                options.then_some(true)
            );
            req.respond(Response::from_string(response).with_status_code(status))
                .unwrap();
        }
        assert_eq!(worker.join().unwrap().unwrap().text, "ok");
    }

    #[test]
    fn emits_text_before_http_completion_and_reads_trailing_usage() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (send, recv) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .complete_with(&[], |text, _| {
                    send.send(text.to_owned()).unwrap();
                    Ok(())
                })
        });
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut len = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.to_lowercase().strip_prefix("content-length: ") {
                len = value.parse().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; len]).unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n").unwrap();
        assert_eq!(recv.recv_timeout(Duration::from_secs(3)).unwrap(), "first");
        socket.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\" second\"}}]}\n\ndata: {\"usage\":{\"total_tokens\":9}}\n\ndata: [DONE]\n\n").unwrap();
        drop(socket);
        let reply = worker.join().unwrap().unwrap();
        assert_eq!(reply.text, "first second");
        assert_eq!(reply.usage.total, Some(9));
    }

    /// Sends one real `complete()` request at a loopback `tiny_http` server and
    /// returns every header that arrived on the wire as lowercased name plus
    /// verbatim value.
    fn captured_headers(provider: &Provider) -> Vec<(String, String)> {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = provider.clone();
        provider.base_url = format!("http://{}/v1/", server.server_addr());
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .complete(&[Message::User {
                    text: "hi".into(),
                    images: vec![],
                }])
        });
        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let headers = req
            .headers()
            .iter()
            .map(|h| {
                (
                    h.field.as_str().as_str().to_ascii_lowercase(),
                    h.value.as_str().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        req.respond(Response::from_string(
            json!({"choices":[{"message":{"content":"ok"}}]}).to_string(),
        ))
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "ok");
        headers
    }

    fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key == &name.to_ascii_lowercase())
            .map(|(_, value)| value.as_str())
    }

    fn count_of(headers: &[(String, String)], name: &str) -> usize {
        headers
            .iter()
            .filter(|(key, _)| key == &name.to_ascii_lowercase())
            .count()
    }

    // C16
    #[test]
    fn api_from_str_and_display_round_trip() {
        assert_eq!(Api::ChatCompletions.to_string(), "chat-completions");
        assert_eq!(Api::Responses.to_string(), "responses");
        assert!(matches!(
            "chat-completions".parse::<Api>().unwrap(),
            Api::ChatCompletions
        ));
        assert!(matches!(
            "responses".parse::<Api>().unwrap(),
            Api::Responses
        ));
        assert_eq!(
            Api::ChatCompletions.to_string().parse::<Api>().unwrap(),
            Api::ChatCompletions
        );
        assert_eq!(
            Api::Responses.to_string().parse::<Api>().unwrap(),
            Api::Responses
        );
        assert_eq!(format!("{}", Api::Responses), "responses");
    }

    // C17
    #[test]
    fn api_serde_uses_kebab_case_strings() {
        assert!(matches!(
            serde_json::from_str::<Api>("\"chat-completions\"").unwrap(),
            Api::ChatCompletions
        ));
        assert!(matches!(
            serde_json::from_str::<Api>("\"responses\"").unwrap(),
            Api::Responses
        ));
        assert_eq!(
            serde_json::to_string(&Api::ChatCompletions).unwrap(),
            "\"chat-completions\""
        );
        assert_eq!(
            serde_json::to_string(&Api::Responses).unwrap(),
            "\"responses\""
        );
        let provider: Provider =
            toml::from_str("api = \"responses\"\nbase_url = \"https://x/v1\"\nmodels = [\"m\"]\n")
                .unwrap();
        assert!(matches!(provider.api, Api::Responses));
    }

    // C18
    #[test]
    fn api_from_str_rejects_unknown_protocols_with_both_values() {
        for input in [
            "Responses",
            "chat_completions",
            "bogus",
            "",
            "Chat Completions",
        ] {
            assert!(input.parse::<Api>().is_err(), "{input}");
            let error = input.parse::<Api>().unwrap_err().to_string();
            assert!(error.contains("chat-completions"), "{input}: {error}");
            assert!(error.contains("responses"), "{input}: {error}");
            if !input.is_empty() {
                assert!(error.contains(input), "{input}: {error}");
            }
        }
    }

    // C19
    #[test]
    fn llm_env_key_wins_over_inline_key() {
        // SAFETY: the variable name is unique to this test, so no other test can
        // observe or mutate it concurrently.
        unsafe { std::env::set_var("NEXI_B1_ENV_WINS", "sk-test-env-456") };
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.api_key_env = Some("NEXI_B1_ENV_WINS".into());
        let headers = captured_headers(&provider);
        // SAFETY: see above; cleaned up before asserting so a failure cannot leak it.
        unsafe { std::env::remove_var("NEXI_B1_ENV_WINS") };
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-env-456")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);
        assert!(!headers.iter().any(|(_, v)| v == "Bearer sk-test-123"));
    }

    // C20
    #[test]
    fn llm_env_key_missing_or_empty_names_the_variable() {
        // SAFETY: unique variable name owned by this test.
        unsafe { std::env::remove_var("NEXI_B1_ENV_MISSING") };
        let mut provider = bare_provider();
        provider.api_key = Some("sk-inline-789".into());
        provider.api_key_env = Some("NEXI_B1_ENV_MISSING".into());
        let error = Llm::new(&provider, "test").err().unwrap().to_string();
        assert_eq!(error, "Environment variable NEXI_B1_ENV_MISSING is not set");
        assert!(error.contains("NEXI_B1_ENV_MISSING"), "{error}");
        assert!(!error.contains("sk-inline-789"), "{error}");

        // SAFETY: unique variable name owned by this test.
        unsafe { std::env::set_var("NEXI_B1_ENV_EMPTY", "   ") };
        provider.api_key_env = Some("NEXI_B1_ENV_EMPTY".into());
        let error = Llm::new(&provider, "test").err().unwrap().to_string();
        // SAFETY: see above; cleaned up before asserting so a failure cannot leak it.
        unsafe { std::env::remove_var("NEXI_B1_ENV_EMPTY") };
        assert!(error.contains("NEXI_B1_ENV_EMPTY"), "{error}");
    }

    // C21
    #[test]
    fn llm_inline_key_used_when_env_absent() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);

        let headers = captured_headers(&bare_provider());
        assert_eq!(count_of(&headers, "authorization"), 0);
    }

    // C22
    #[test]
    fn llm_sends_configured_custom_headers() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.headers = std::collections::BTreeMap::from([
            (
                "HTTP-Referer".to_string(),
                "https://example.com".to_string(),
            ),
            ("X-Title".to_string(), "Nexi Agent".to_string()),
        ]);
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "http-referer"),
            Some("https://example.com")
        );
        assert_eq!(header_value(&headers, "x-title"), Some("Nexi Agent"));
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
    }

    // C23
    #[test]
    fn llm_resolved_key_beats_authorization_header() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.headers = std::collections::BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer bogus-key".to_string(),
        )]);
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);
        assert!(!headers.iter().any(|(_, v)| v == "Bearer bogus-key"));
    }

    #[test]
    fn rejects_invalid_input_and_failed_responses() {
        assert!(Image::from_bytes(b"not an image").is_err());
        assert!(
            Api::Responses
                .reply(&json!({"status":"incomplete"}))
                .is_err()
        );
        assert!(
            Api::ChatCompletions
                .reply(&json!({"error":{"message":"failure"}}))
                .is_err()
        );
    }

    // -------------------------------------------------------------------------
    // B1 — request wiring for the model configuration schema
    // -------------------------------------------------------------------------

    fn tokens(value: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(value).unwrap()
    }

    /// Runs one real `complete()` against a loopback server and returns the JSON
    /// body that arrived. The canned reply satisfies both protocols.
    fn body_with(settings: ModelSettings, api: Api, path: &str) -> Value {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.api = api;
        provider.base_url = format!("http://{}/v1/", server.server_addr());
        provider.settings = std::collections::BTreeMap::from([("test".to_owned(), settings)]);
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .complete(&[Message::User {
                    text: "hi".into(),
                    images: vec![],
                }])
        });
        let mut req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(req.url(), path);
        let mut body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        req.respond(Response::from_string(
            json!({
                "choices":[{"message":{"content":"ok"}}],
                "status":"completed",
                "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "ok");
        let prompt = if path.ends_with("/responses") {
            body.as_object_mut()
                .unwrap()
                .remove("instructions")
                .unwrap()
        } else {
            let first = body["messages"].as_array_mut().unwrap().remove(0);
            assert_eq!(first["role"], "system");
            first["content"].clone()
        };
        assert!(
            prompt
                .as_str()
                .unwrap()
                .starts_with("You are Nexi Agent, a coding agent developed by Nexifle Labs. ")
        );
        assert!(prompt.as_str().unwrap().contains("workspace root"));
        let key = if path.ends_with("/responses") {
            "input"
        } else {
            "messages"
        };
        let context = body[key].as_array_mut().unwrap().remove(0);
        assert!(
            context["content"]
                .as_str()
                .unwrap()
                .starts_with("Nexi was launched in ")
        );
        // Check the shared tool list before comparing model-specific fields.
        let definitions = body.as_object_mut().unwrap().remove("tools").unwrap();
        let names: Vec<_> = definitions
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                assert_eq!(item["type"], "function");
                let spec = if path.ends_with("/responses") {
                    item
                } else {
                    &item["function"]
                };
                spec["name"].as_str().unwrap()
            })
            .collect();
        assert_eq!(
            names,
            [
                "read",
                "write",
                "edit",
                "search",
                "exec",
                "list_commands",
                "command_output",
                "stop_command",
                "read_result",
                "context_recall",
                "context_record"
            ]
        );
        body
    }

    fn thinking_with(
        default_effort: Option<Effort>,
        format: Option<RequestFormat>,
        budget: Option<Budget>,
        mapping: &[(Effort, EffortValue)],
    ) -> ModelSettings {
        ModelSettings {
            thinking: Some(Thinking {
                support: Some(Tristate::Enabled),
                default_effort,
                format,
                budget,
                mapping: mapping
                    .iter()
                    .cloned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
                ..Thinking::default()
            }),
            ..ModelSettings::default()
        }
    }

    // B1-L01
    #[test]
    fn legacy_reasoning_effort_uses_the_default_streaming_body() {
        let plain = body_with(
            ModelSettings::default(),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(
            plain,
            json!({"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}})
        );

        let chat = body_with(
            ModelSettings {
                reasoning_effort: Some("medium".into()),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(
            chat,
            json!({
                "model":"test",
                "messages":[{"role":"user","content":"hi"}],
                "stream":true, "stream_options":{"include_usage":true},
                "reasoning_effort":"medium"
            })
        );

        let responses = body_with(
            ModelSettings {
                reasoning_effort: Some("medium".into()),
                ..ModelSettings::default()
            },
            Api::Responses,
            "/v1/responses",
        );
        assert_eq!(
            responses,
            json!({
                "model":"test",
                "input":[{"role":"user","content":"hi"}],
                "store":false, "stream":true,
                "reasoning":{"effort":"medium"}
            })
        );
    }

    // B1-L02
    #[test]
    fn thinking_budget_sends_the_mapped_token_count() {
        let mapped = body_with(
            thinking_with(
                Some(Effort::Medium),
                Some(RequestFormat::ThinkingBudget),
                Some(Budget::Fixed(tokens(8_192))),
                &[(Effort::Medium, EffortValue::Tokens(4_096))],
            ),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(mapped["thinking"], json!({"budget_tokens":4096}));
        assert!(mapped.get("reasoning_effort").is_none(), "{mapped}");

        // Without a token mapping the fixed budget is used.
        let fixed = body_with(
            thinking_with(
                None,
                Some(RequestFormat::ThinkingBudget),
                Some(Budget::Fixed(tokens(8_192))),
                &[],
            ),
            Api::Responses,
            "/v1/responses",
        );
        assert_eq!(fixed["thinking"], json!({"budget_tokens":8192}));

        // `auto` and no mapping: nothing is sent at all.
        let silent = body_with(
            thinking_with(None, Some(RequestFormat::ThinkingBudget), None, &[]),
            Api::Responses,
            "/v1/responses",
        );
        assert!(silent.get("thinking").is_none(), "{silent}");
        assert!(silent.get("reasoning").is_none(), "{silent}");
    }

    // B1-L03
    #[test]
    fn custom_format_sets_the_dotted_path() {
        let budget = body_with(
            thinking_with(
                Some(Effort::High),
                Some(RequestFormat::Custom("thinking.budget_tokens".into())),
                None,
                &[(Effort::High, EffortValue::Tokens(2_048))],
            ),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(budget["thinking"], json!({"budget_tokens":2048}));

        let effort = body_with(
            thinking_with(
                Some(Effort::Low),
                Some(RequestFormat::Custom("reasoning.effort".into())),
                None,
                &[(Effort::Low, EffortValue::String("low".into()))],
            ),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(effort["reasoning"], json!({"effort":"low"}));
        assert!(effort.get("reasoning_effort").is_none(), "{effort}");
    }

    // B1-L04
    #[test]
    fn thinking_formats_and_omit_sentinels() {
        let root = body_with(
            thinking_with(
                Some(Effort::High),
                Some(RequestFormat::ReasoningEffort),
                None,
                &[(Effort::High, EffortValue::String("high".into()))],
            ),
            Api::Responses,
            "/v1/responses",
        );
        assert_eq!(root["reasoning_effort"], json!("high"));
        assert!(root.get("reasoning").is_none(), "{root}");

        let nested = body_with(
            thinking_with(
                Some(Effort::Medium),
                Some(RequestFormat::ReasoningEffortNested),
                None,
                &[(Effort::Medium, EffortValue::String("medium".into()))],
            ),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(nested["reasoning"], json!({"effort":"medium"}));
        assert!(nested.get("reasoning_effort").is_none(), "{nested}");

        // `Auto` follows the protocol default and falls back to the effort name
        // when the mapping has no entry.
        for (api, path) in [
            (Api::Responses, "/v1/responses"),
            (Api::ChatCompletions, "/v1/chat/completions"),
        ] {
            let auto = body_with(
                thinking_with(Some(Effort::Max), Some(RequestFormat::Auto), None, &[]),
                api,
                path,
            );
            if matches!(api, Api::Responses) {
                assert_eq!(auto["reasoning"], json!({"effort":"max"}));
            } else {
                assert_eq!(auto["reasoning_effort"], json!("max"));
            }
        }

        for sentinel in [EffortValue::Omit, EffortValue::Unsupported] {
            let silent = body_with(
                thinking_with(
                    Some(Effort::High),
                    Some(RequestFormat::ReasoningEffort),
                    Some(Budget::Fixed(tokens(1_024))),
                    &[(Effort::High, sentinel.clone())],
                ),
                Api::ChatCompletions,
                "/v1/chat/completions",
            );
            assert!(
                silent.get("reasoning_effort").is_none(),
                "{sentinel:?}: {silent}"
            );
            assert!(silent.get("thinking").is_none(), "{silent}");
        }
    }

    // B1-L05
    #[test]
    fn output_limit_uses_the_protocol_field() {
        let chat = body_with(
            ModelSettings {
                max_output_tokens: Some(tokens(32_000)),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(chat["max_tokens"], json!(32_000));

        let chat_default = body_with(
            ModelSettings {
                max_output_tokens: Some(tokens(32_000)),
                default_output_tokens: Some(tokens(4_096)),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(chat_default["max_tokens"], json!(4_096));

        let responses = body_with(
            ModelSettings {
                max_output_tokens: Some(tokens(32_000)),
                default_output_tokens: Some(tokens(4_096)),
                ..ModelSettings::default()
            },
            Api::Responses,
            "/v1/responses",
        );
        assert_eq!(responses["max_output_tokens"], json!(4_096));
        assert!(responses.get("max_tokens").is_none(), "{responses}");

        let unlimited = body_with(
            ModelSettings::default(),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert!(unlimited.get("max_tokens").is_none(), "{unlimited}");
    }

    // B1-L06
    #[test]
    fn extra_params_merge_never_overrides_the_protocol_keys() {
        let body = body_with(
            ModelSettings {
                advanced: Some(Advanced {
                    temperature: Some(0.2),
                    top_p: Some(0.95),
                    extra_params: std::collections::BTreeMap::from([
                        ("model".to_string(), toml::Value::String("evil".into())),
                        (
                            "messages".to_string(),
                            toml::Value::String("overwritten".into()),
                        ),
                        ("stream".to_string(), toml::Value::Boolean(false)),
                        ("temperature".to_string(), toml::Value::Float(0.5)),
                        ("seed".to_string(), toml::Value::Integer(7)),
                    ]),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(body["model"], json!("test"));
        assert_eq!(body["messages"], json!([{"role":"user","content":"hi"}]));
        assert_eq!(body["stream"], true);
        // A later extra param wins over the first-class advanced value.
        assert_eq!(body["temperature"], json!(0.5));
        assert_eq!(body["top_p"], json!(0.95));
        assert_eq!(body["seed"], json!(7));
    }

    // B1-L07
    #[test]
    fn per_model_api_override_changes_endpoint_and_body_shape() {
        let body = body_with(
            ModelSettings {
                api: Some(Api::ChatCompletions),
                ..ModelSettings::default()
            },
            Api::Responses,
            "/v1/chat/completions",
        );
        assert_eq!(
            body,
            json!({"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}})
        );
        assert!(body.get("store").is_none(), "{body}");
    }

    // B1-L08
    #[test]
    fn advanced_headers_win_over_provider_headers() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.headers = std::collections::BTreeMap::from([
            ("X-Title".to_string(), "Provider".to_string()),
            (
                "HTTP-Referer".to_string(),
                "https://provider.example".to_string(),
            ),
        ]);
        provider.settings = std::collections::BTreeMap::from([(
            "test".to_string(),
            ModelSettings {
                advanced: Some(Advanced {
                    headers: std::collections::BTreeMap::from([
                        ("x-title".to_string(), "Model".to_string()),
                        ("X-Model".to_string(), "1".to_string()),
                    ]),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
        )]);
        let headers = captured_headers(&provider);
        assert_eq!(header_value(&headers, "x-title"), Some("Model"));
        assert_eq!(count_of(&headers, "x-title"), 1);
        assert_eq!(
            header_value(&headers, "http-referer"),
            Some("https://provider.example")
        );
        assert_eq!(header_value(&headers, "x-model"), Some("1"));
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
    }

    // B1-L09
    #[test]
    fn thinking_request_tuning_stays_optional() {
        // temperature, top_p and an explicit timeout do not change the body when
        // they are absent, and a retry budget is accepted without altering it.
        let body = body_with(
            ModelSettings {
                advanced: Some(Advanced {
                    max_retries: Some(0),
                    request_timeout_secs: Some(5),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(
            body,
            json!({"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}})
        );

        let tuned = body_with(
            ModelSettings {
                advanced: Some(Advanced {
                    temperature: Some(1.0),
                    top_p: Some(0.5),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(tuned["temperature"], json!(1.0));
        assert_eq!(tuned["top_p"], json!(0.5));
    }

    // B1-L10
    #[test]
    fn unsupported_effort_suppresses_the_fixed_thinking_budget() {
        // Ticket B1.5: an effort explicitly mapped to `Omit`/`Unsupported` sends
        // nothing at all, even when `thinking.budget` is `Fixed`.
        for sentinel in [EffortValue::Unsupported, EffortValue::Omit] {
            let body = body_with(
                thinking_with(
                    Some(Effort::High),
                    Some(RequestFormat::ThinkingBudget),
                    Some(Budget::Fixed(tokens(4_096))),
                    &[(Effort::High, sentinel.clone())],
                ),
                Api::ChatCompletions,
                "/v1/chat/completions",
            );
            assert!(
                body.get("thinking").is_none(),
                "{sentinel:?} must not send a budget: {body}"
            );
            assert!(
                body.get("reasoning_effort").is_none(),
                "{sentinel:?}: {body}"
            );
        }
    }

    // B1-L11
    #[test]
    fn fixed_thinking_budget_is_sent_when_no_effort_is_resolved() {
        // "or `budget` when `Fixed`" covers the request-wide budget: no
        // `default_effort` and no `reasoning_effort` means nothing else can
        // suppress it.
        let body = body_with(
            thinking_with(
                None,
                Some(RequestFormat::ThinkingBudget),
                Some(Budget::Fixed(tokens(4_096))),
                &[],
            ),
            Api::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(body["thinking"], json!({"budget_tokens":4096}));
        assert!(body.get("reasoning_effort").is_none(), "{body}");
    }

    #[test]
    fn responses_extra_instructions_are_appended_after_shared_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let expected_base = tools.instructions();
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.api = Api::Responses;
        provider.base_url = format!("http://{}/v1/", server.server_addr());
        provider.settings = std::collections::BTreeMap::from([(
            "test".to_owned(),
            ModelSettings {
                advanced: Some(Advanced {
                    extra_params: std::collections::BTreeMap::from([(
                        "instructions".to_owned(),
                        toml::Value::String("Always reply briefly.".into()),
                    )]),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
        )]);
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test").unwrap().turn(
                &[Message::User {
                    text: "hi".into(),
                    images: vec![],
                }],
                &tools,
                |_, _| Ok(()),
                |_| Ok(()),
            )
        });
        let mut req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        req.respond(Response::from_string(
            json!({
                "status":"completed",
                "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]
            })
            .to_string(),
        ))
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "ok");
        assert_eq!(
            body["instructions"].as_str(),
            Some(format!("{expected_base}\n\nAlways reply briefly.").as_str())
        );
    }

    #[test]
    fn global_timeout_and_retries_precedence() {
        use crate::config::{Advanced, DEFAULT_MAX_RETRIES, DEFAULT_REQUEST_TIMEOUT_SECS};

        let server = Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.server_addr());

        // Built-in defaults when using `Llm::new` without config.
        let bare = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: base_url.clone(),
            api_key: None,
            api_key_env: None,
            models: vec!["plain".into()],
            headers: Default::default(),
            settings: Default::default(),
        };
        let default_client = Llm::new(&bare, "plain").unwrap();
        assert_eq!(default_client.timeout_secs(), DEFAULT_REQUEST_TIMEOUT_SECS);
        assert_eq!(default_client.max_retries(), DEFAULT_MAX_RETRIES);

        // Global < preset < model precedence after `with_efforts()`.
        let mut config: Config = toml::from_str(&format!(
            r#"
default_model = "p/plain"
request_timeout_secs = 45
max_retries = 0

[presets.slow]
advanced.request_timeout_secs = 90
advanced.max_retries = 4

[providers.p]
api = "chat-completions"
base_url = "{base_url}"
models = ["plain", "from-preset", "from-model"]

[providers.p.settings.from-preset]
preset = "slow"

[providers.p.settings.from-model]
preset = "slow"
advanced.request_timeout_secs = 15
advanced.max_retries = 2
"#
        ))
        .unwrap();
        let runtime = config.with_efforts();
        let provider = &runtime.providers["p"];

        let plain = Llm::with_config(provider, "plain", &runtime).unwrap();
        assert_eq!(plain.timeout_secs(), 45);
        assert_eq!(plain.max_retries(), 0);

        let from_preset = Llm::with_config(provider, "from-preset", &runtime).unwrap();
        assert_eq!(from_preset.timeout_secs(), 90);
        assert_eq!(from_preset.max_retries(), 4);

        let from_model = Llm::with_config(provider, "from-model", &runtime).unwrap();
        assert_eq!(from_model.timeout_secs(), 15);
        assert_eq!(from_model.max_retries(), 2);

        // Per-model `max_retries = 0` overrides a non-zero global value.
        config.max_retries = 5;
        config
            .model_settings_mut("p", "plain")
            .advanced
            .get_or_insert_with(Advanced::default)
            .max_retries = Some(0);
        let runtime = config.with_efforts();
        let overridden = Llm::with_config(&runtime.providers["p"], "plain", &runtime).unwrap();
        assert_eq!(overridden.max_retries(), 0);

        // Behavioral check: global `max_retries = 0` sends exactly one request on HTTP 503.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let listener = std::thread::spawn(move || {
            while let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(200)) {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = req.respond(
                    Response::from_string(r#"{"error":{"message":"busy"}}"#).with_status_code(503),
                );
            }
        });
        assert!(plain.complete(&[]).is_err());
        listener.join().unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn with_effort_preserves_mapping_supersedes_legacy_and_shares_runtime() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", server.server_addr());
        let config = toml::from_str::<Config>(&format!(
            r#"
default_model = "p/budget"

[presets.budget-preset]
thinking.format = "thinking-budget"
thinking.budget = 2048
thinking.mapping = {{ off = "omit", minimal = 0, low = 1024, high = 8192 }}
advanced.temperature = 0.25

[providers.p]
api = "chat-completions"
base_url = "{base_url}"
models = ["budget", "budget-bool", "custom", "legacy", "resp"]

[providers.p.settings.budget]
preset = "budget-preset"
reasoning_effort = "HIGH"

[providers.p.settings.budget-bool]
thinking.format = "thinking-budget"
thinking.budget = 2048
thinking.mapping = {{ off = false }}

[providers.p.settings.custom]
thinking.format = "custom:extra.think"
thinking.mapping = {{ off = false, low = "light", high = 4096 }}

[providers.p.settings.legacy]
reasoning_effort = "HIGH"

[providers.p.settings.resp]
api = "responses"
thinking.mapping = {{ off = "omit", high = "deep" }}
"#
        ))
        .unwrap()
        .with_efforts();

        let provider = &config.providers["p"];
        let base = Llm::with_config(provider, "budget", &config).unwrap();
        assert_eq!(base.effort.as_deref(), Some("HIGH"));

        let payload_of = |client: &Llm| {
            let mut body = json!({});
            client.api.thinking(&mut body, &client.settings);
            apply_advanced(&mut body, &client.settings);
            body
        };

        let omitted = base.clone().with_effort(Effort::Off);
        assert!(std::sync::Arc::ptr_eq(&base.runtime, &omitted.runtime));
        assert_eq!(omitted.effort.as_deref(), Some("off"));
        let omitted_body = payload_of(&omitted);
        assert!(omitted_body.get("thinking").is_none(), "{omitted_body}");
        assert!(
            omitted_body.get("reasoning_effort").is_none(),
            "{omitted_body}"
        );
        assert_eq!(omitted_body["temperature"], json!(0.25));

        let zero = base.clone().with_effort(Effort::Minimal);
        assert_eq!(payload_of(&zero)["thinking"], json!({"budget_tokens": 0}));

        let low = base.clone().with_effort(Effort::Low);
        assert_eq!(payload_of(&low)["thinking"], json!({"budget_tokens": 1024}));

        let high = base.clone().with_effort(Effort::High);
        assert_eq!(
            payload_of(&high)["thinking"],
            json!({"budget_tokens": 8192})
        );

        // Base client remains untouched.
        assert_eq!(base.effort.as_deref(), Some("HIGH"));
        assert_eq!(
            payload_of(&base)["thinking"],
            json!({"budget_tokens": 8192})
        );

        let custom = Llm::with_config(provider, "custom", &config).unwrap();
        let custom_off = custom.clone().with_effort(Effort::Off);
        assert!(std::sync::Arc::ptr_eq(&custom.runtime, &custom_off.runtime));
        assert_eq!(payload_of(&custom_off), json!({"extra": {"think": false}}));
        let custom_low = custom.clone().with_effort(Effort::Low);
        assert_eq!(
            payload_of(&custom_low),
            json!({"extra": {"think": "light"}})
        );
        let custom_high = custom.clone().with_effort(Effort::High);
        assert_eq!(payload_of(&custom_high), json!({"extra": {"think": 4096}}));

        let legacy = Llm::with_config(provider, "legacy", &config).unwrap();
        assert_eq!(payload_of(&legacy), json!({"reasoning_effort": "HIGH"}));
        let legacy_over = legacy.clone().with_effort(Effort::High);
        assert!(std::sync::Arc::ptr_eq(
            &legacy.runtime,
            &legacy_over.runtime
        ));
        assert_eq!(legacy_over.effort.as_deref(), Some("high"));
        assert_eq!(
            payload_of(&legacy_over),
            json!({"reasoning_effort": "high"})
        );

        let budget_bool = Llm::with_config(provider, "budget-bool", &config).unwrap();
        let budget_bool_off = budget_bool.clone().with_effort(Effort::Off);
        assert!(std::sync::Arc::ptr_eq(
            &budget_bool.runtime,
            &budget_bool_off.runtime
        ));
        assert_eq!(
            payload_of(&budget_bool_off),
            json!({"thinking": {"budget_tokens": 2048}})
        );

        let resp = Llm::with_config(provider, "resp", &config).unwrap();
        let resp_high = resp.clone().with_effort(Effort::High);
        assert!(std::sync::Arc::ptr_eq(&resp.runtime, &resp_high.runtime));
        assert_eq!(
            payload_of(&resp_high),
            json!({"reasoning": {"effort": "deep"}})
        );
        let resp_low = resp.clone().with_effort(Effort::Low);
        assert_eq!(
            payload_of(&resp_low),
            json!({"reasoning": {"effort": "low"}})
        );
        let resp_off = resp.clone().with_effort(Effort::Off);
        assert_eq!(payload_of(&resp_off), json!({}));
    }

    #[test]
    fn mail_event_emits_received_at_all_three_sites_without_body() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let team = crate::team::Team::new(client.clone(), dir.path().into());

        // Spawn a child and hold its HTTP request open so it stays active.
        team.root()
            .call("spawn_agent", &json!({"name": "alpha", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");

        // Site 1: mail queued before turn starts.
        team.send(Some(1), 0, "SECRET_START").unwrap();

        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_team = team.clone();
        let worker_dir = dir.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let mut tools = Tools::new(&worker_dir).unwrap();
            tools.member = Some(worker_team.root());
            let mut events = Vec::new();
            let mut deltas = String::new();
            let first_reply = client
                .turn(
                    &[Message::User {
                        text: "coordinate".into(),
                        images: vec![],
                    }],
                    &tools,
                    |delta, _| {
                        deltas.push_str(delta);
                        Ok(())
                    },
                    |event| {
                        // Site 2: inject mail during the tool round so it is
                        // drained immediately after calls.run finishes.
                        if matches!(
                            &event,
                            Progress::Started { name, .. } if name == "list_agents"
                        ) {
                            worker_team.send(Some(1), 0, "SECRET_TOOL")?;
                        }
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            done_tx.send(first_reply.text).unwrap();
            wake_rx.recv().unwrap();
            let reply = client
                .turn(
                    &[],
                    &tools,
                    |delta, _| {
                        deltas.push_str(delta);
                        Ok(())
                    },
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events, deltas)
        });

        let receive = || {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("supervisor request");
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            (req, body)
        };

        // Round 1 sees SECRET_START; respond with a tool call to trigger site 2.
        let (req1, body1) = receive();
        assert!(body1.to_string().contains("SECRET_START"), "{body1}");
        req1.respond(Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "call-1",
                            "type": "function",
                            "function": {"name": "list_agents", "arguments": "{}"}
                        }]
                    }
                }]
            })
            .to_string(),
        ))
        .unwrap();

        // Round 2 sees SECRET_TOOL; root returns naturally instead of auto-waiting.
        let (req2, body2) = receive();
        assert!(body2.to_string().contains("SECRET_TOOL"), "{body2}");
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"delta": {"content": "premature"}}]})
        );
        req2.respond(Response::from_string(sse).with_header(
            tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
        ))
        .unwrap();

        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            "premature"
        );
        assert_ne!(team.snapshot(0)[0].status, crate::team::Status::Waiting);

        // Site 3: complete the child with SECRET_END and wake idle root.
        child_req
            .respond(Response::from_string(
                json!({"choices": [{"message": {"content": "SECRET_END"}}]}).to_string(),
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !team.pending_mail() {
            assert!(
                std::time::Instant::now() < deadline,
                "expected pending mail"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        wake_tx.send(()).unwrap();

        // Round 3 sees both the committed commentary and SECRET_END; finish cleanly.
        let (req3, body3) = receive();
        assert!(body3.to_string().contains("SECRET_END"), "{body3}");
        assert!(
            body3["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"] == "premature"),
            "{body3}"
        );
        req3.respond(Response::from_string(
            json!({"choices": [{"message": {"content": "final"}}]}).to_string(),
        ))
        .unwrap();

        let (reply, events, deltas) = worker.join().unwrap();
        team.close();

        assert_eq!(reply.text, "final");
        assert!(deltas.contains("premature"), "{deltas:?}");

        let received_positions: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| {
                matches!(event, Progress::Received(summary) if summary == "supervisor/alpha")
                    .then_some(i)
            })
            .collect();
        assert_eq!(received_positions.len(), 2, "{events:?}");
        let completed_positions: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(i, event)| {
                matches!(event, Progress::Completed(summary) if summary == "supervisor/alpha")
                    .then_some(i)
            })
            .collect();
        assert_eq!(completed_positions.len(), 1, "{events:?}");
        let started_pos = events
            .iter()
            .position(
                |event| matches!(event, Progress::Started { name, .. } if name == "list_agents"),
            )
            .unwrap();
        let finished_pos = events
            .iter()
            .position(|event| matches!(event, Progress::Finished { .. }))
            .unwrap();
        assert!(received_positions[0] < started_pos, "{events:?}");
        assert!(
            received_positions[1] > finished_pos && received_positions[1] < completed_positions[0],
            "{events:?}"
        );

        let rendered_events = format!("{events:?}");
        for secret in ["SECRET_START", "SECRET_TOOL", "SECRET_END"] {
            assert!(!rendered_events.contains(secret), "{rendered_events}");
        }
    }

    fn write_skill(root: &std::path::Path, name: &str, content: &str) {
        let dir = root.join(".agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    fn skill_client(server: &Server, api: Api) -> Llm {
        let mut provider = bare_provider();
        provider.api = api;
        provider.base_url = format!("http://{}/v1", server.server_addr());
        provider.settings.insert(
            "test".into(),
            crate::config::ModelSettings {
                capabilities: Some(crate::config::Capabilities {
                    streaming: Some(Tristate::Disabled),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        Llm::new(&provider, "test").unwrap()
    }

    fn final_reply(api: Api, text: &str) -> Value {
        match api {
            Api::ChatCompletions => json!({"choices":[{"message":{"content":text}}]}),
            Api::Responses => json!({"output":[{"type":"message","content":[
                {"type":"output_text","text":text}
            ]}]}),
        }
    }

    fn receive_request(server: &Server) -> (tiny_http::Request, Value) {
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        (request, body)
    }

    fn user_message(text: &str) -> Message {
        Message::User {
            text: text.into(),
            images: vec![],
        }
    }

    fn steer(id: u64, text: &str) -> crate::llm::tools::Steer {
        crate::llm::tools::Steer {
            id,
            prompt: crate::chat::Prompt {
                text: text.into(),
                images: vec![],
            },
        }
    }

    #[test]
    fn slash_skill_loads_once_and_reports_duplicate_as_cached() {
        for api in [Api::ChatCompletions, Api::Responses] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let client = skill_client(&server, api);
            let dir = tempfile::tempdir().unwrap();
            write_skill(
                dir.path(),
                "demo",
                "---\ndescription: Demo skill\n---\n# Demo\nDEMO-SKILL-BODY\n",
            );
            let mut tools = Tools::new(dir.path()).unwrap();
            let team = crate::team::Team::new(client.clone(), dir.path().to_path_buf());
            tools.member = Some(team.root());
            let worker = std::thread::spawn(move || {
                let mut events = Vec::new();
                let mut progress = |event| {
                    events.push(event);
                    Ok(())
                };
                let first = client
                    .turn(
                        &[Message::User {
                            text: "/demo first task".into(),
                            images: vec![],
                        }],
                        &tools,
                        |_, _| Ok(()),
                        &mut progress,
                    )
                    .unwrap();
                let second = client
                    .turn(
                        &[Message::User {
                            text: "/demo second task".into(),
                            images: vec![],
                        }],
                        &tools,
                        |_, _| Ok(()),
                        &mut progress,
                    )
                    .unwrap();
                let loaded = tools.context.borrow().skill_loaded("demo");
                (first.text, second.text, events, loaded)
            });
            let receive = || {
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                (request, body)
            };
            let (request, first) = receive();
            let items = match api {
                Api::ChatCompletions => first["messages"].as_array().unwrap(),
                Api::Responses => first["input"].as_array().unwrap(),
            };
            let skill_pos = items
                .iter()
                .position(|item| item.to_string().contains("DEMO-SKILL-BODY"))
                .expect("skill instructions in request");
            let prompt_pos = items
                .iter()
                .position(|item| item.to_string().contains("/demo first task"))
                .expect("slash prompt in request");
            assert!(skill_pos < prompt_pos, "{first}");
            let skill_item = &items[skill_pos];
            assert_eq!(skill_item["role"], "user");
            assert!(
                skill_item["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("<skill name=\"demo\">")
            );
            match api {
                Api::Responses => assert_eq!(skill_item["type"], "message"),
                Api::ChatCompletions => assert!(skill_item.get("type").is_none()),
            }
            assert!(items[prompt_pos].get("type").is_none());
            assert_eq!(items[prompt_pos]["content"], "/demo first task");
            request
                .respond(Response::from_string(final_reply(api, "one").to_string()))
                .unwrap();

            let (request, second) = receive();
            let rendered = second.to_string();
            assert_eq!(rendered.matches("DEMO-SKILL-BODY").count(), 1, "{second}");
            assert!(rendered.contains("/demo second task"), "{second}");
            request
                .respond(Response::from_string(final_reply(api, "two").to_string()))
                .unwrap();

            let (first, second, events, loaded) = worker.join().unwrap();
            assert_eq!((first.as_str(), second.as_str()), ("one", "two"));
            assert!(loaded);
            assert_eq!(events.len(), 4, "{events:?}");
            assert!(matches!(
                &events[0],
                Progress::Started { name, target, .. }
                    if name == "load_skill" && target == "demo"
            ));
            assert!(matches!(
                &events[1],
                Progress::Finished {
                    error: None,
                    name: None,
                    ..
                }
            ));
            assert!(matches!(
                &events[2],
                Progress::Started { name, target, .. }
                    if name == "load_skill" && target == "demo"
            ));
            assert!(matches!(
                &events[3],
                Progress::Finished {
                    error: None,
                    name: Some("skill_cached"),
                    ..
                }
            ));
            team.close();
        }
    }

    #[test]
    fn embedded_or_later_line_skill_text_is_never_loaded() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = skill_client(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "demo", "# Demo\nDEMO-SKILL-BODY\n");
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = client
                .turn(
                    &[
                        Message::User {
                            text: "please use /demo here".into(),
                            images: vec![],
                        },
                        Message::User {
                            text: "first line\n/demo later".into(),
                            images: vec![],
                        },
                    ],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            let loaded = tools.context.borrow().skill_loaded("demo");
            (reply.text, events, loaded)
        });
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        let rendered = body.to_string();
        assert!(!rendered.contains("DEMO-SKILL-BODY"), "{body}");
        assert!(rendered.contains("please use /demo here"));
        assert!(rendered.contains("first line\\n/demo later"));
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "done").to_string(),
            ))
            .unwrap();
        let (text, events, loaded) = worker.join().unwrap();
        assert_eq!(text, "done");
        assert!(events.is_empty(), "{events:?}");
        assert!(!loaded);
    }

    #[test]
    fn steer_skill_loads_before_prompt_and_reports_after_steered() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = skill_client(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "demo", "# Demo\nDEMO-SKILL-BODY\n");
        let tools = Tools::new(dir.path()).unwrap();
        {
            let mut steers = tools.steers.lock().unwrap();
            steers.pending.push(crate::llm::tools::Steer {
                id: 7,
                prompt: crate::chat::Prompt {
                    text: "/demo via steer".into(),
                    images: vec![],
                },
            });
        }
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = client
                .turn(
                    &[],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            let loaded = tools.context.borrow().skill_loaded("demo");
            (reply.text, events, loaded)
        });
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        let rendered = body.to_string();
        assert_eq!(rendered.matches("DEMO-SKILL-BODY").count(), 1, "{body}");
        assert!(rendered.contains("/demo via steer"), "{body}");
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "done").to_string(),
            ))
            .unwrap();
        let (text, events, loaded) = worker.join().unwrap();
        assert_eq!(text, "done");
        assert!(loaded);
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(matches!(
            &events[0],
            Progress::Steered { reply: None, ids } if ids == &vec![7]
        ));
        assert!(matches!(
            &events[1],
            Progress::Started { name, target, .. }
                if name == "load_skill" && target == "demo"
        ));
        assert!(matches!(
            &events[2],
            Progress::Finished {
                error: None,
                name: None,
                ..
            }
        ));
    }

    #[test]
    fn failed_slash_skill_surfaces_error_without_sending_prompt() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "demo", "# Demo\nDEMO-SKILL-BODY\n");
        let tools = Tools::new(dir.path()).unwrap();
        std::fs::remove_file(dir.path().join(".agents/skills/demo/SKILL.md")).unwrap();
        let client = Llm::new(&bare_provider(), "test").unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let result = client.turn(
                &[Message::User {
                    text: "/demo task".into(),
                    images: vec![],
                }],
                &tools,
                |_, _| Ok(()),
                |event| {
                    events.push(event);
                    Ok(())
                },
            );
            let loaded = tools.context.borrow().skill_loaded("demo");
            let len = tools.context.borrow().len();
            (
                result.err().map(|error| error.to_string()),
                events,
                loaded,
                len,
            )
        });
        let (error, events, loaded, len) = worker.join().unwrap();
        let error = error.expect("failed skill load fails the turn");
        assert!(error.contains("Failed to load skill demo"), "{error}");
        assert!(!error.contains('\n') && !error.chars().any(char::is_control));
        assert!(!loaded);
        assert_eq!(len, 0, "failed skill turn must not ingest the prompt");
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            &events[0],
            Progress::Started { name, target, .. }
                if name == "load_skill" && target == "demo"
        ));
        assert!(matches!(
            &events[1],
            Progress::Finished {
                error: Some(_),
                name: None,
                ..
            }
        ));
    }

    #[test]
    fn skills_refresh_between_turns_and_deleted_slash_fails_closed() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = skill_client(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        write_skill(
            dir.path(),
            "alpha",
            "---\ndescription: Alpha one\n---\nALPHA-ONE\n",
        );
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let mut progress = |event| {
                events.push(event);
                Ok(())
            };
            let first = client
                .turn(
                    &[user_message("/alpha first")],
                    &tools,
                    |_, _| Ok(()),
                    &mut progress,
                )
                .unwrap();
            let second = client
                .turn(
                    &[user_message("/beta second")],
                    &tools,
                    |_, _| Ok(()),
                    &mut progress,
                )
                .unwrap();
            let third = client.turn(
                &[user_message("/beta third")],
                &tools,
                |_, _| Ok(()),
                &mut progress,
            );
            let alpha_loaded = tools.context.borrow().skill_loaded("alpha");
            let beta_loaded = tools.context.borrow().skill_loaded("beta");
            (
                first.text,
                second.text,
                third.err().map(|error| error.to_string()),
                events,
                alpha_loaded,
                beta_loaded,
            )
        });
        let (request, first) = receive_request(&server);
        let rendered = first.to_string();
        assert!(rendered.contains("- alpha: Alpha one"), "{first}");
        assert!(rendered.contains("ALPHA-ONE"), "{first}");
        assert!(rendered.contains("Loaded skill guidance"), "{first}");

        // Change priority, body, catalog and manual visibility while the turn is
        // in flight; the next turn must re-discover without clearing the cache.
        let priority = dir.path().join(".nexi-agent/skills/alpha");
        std::fs::create_dir_all(&priority).unwrap();
        std::fs::write(
            priority.join("SKILL.md"),
            "---\ndescription: Alpha nexi\n---\nALPHA-NEXI\n",
        )
        .unwrap();
        write_skill(
            dir.path(),
            "beta",
            "---\ndescription: Beta\n---\nBETA-BODY\n",
        );
        write_skill(
            dir.path(),
            "manual",
            "---\ndescription: Manual\ndisable-model-invocation: true\n---\nMANUAL-BODY\n",
        );
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "one").to_string(),
            ))
            .unwrap();

        let (request, second) = receive_request(&server);
        let tools_text = second["tools"].to_string();
        assert!(tools_text.contains("- alpha: Alpha nexi"), "{second}");
        assert!(tools_text.contains("- beta: Beta"), "{second}");
        assert!(!tools_text.contains("- manual"), "{second}");
        let rendered = second.to_string();
        assert!(rendered.contains("Loaded skill guidance"), "{second}");
        assert_eq!(rendered.matches("ALPHA-ONE").count(), 1, "{second}");
        assert!(!rendered.contains("ALPHA-NEXI"), "{second}");
        assert!(!rendered.contains("MANUAL-BODY"), "{second}");
        assert_eq!(rendered.matches("BETA-BODY").count(), 1, "{second}");
        assert!(rendered.contains("/beta second"), "{second}");
        std::fs::remove_dir_all(dir.path().join(".agents/skills/beta")).unwrap();
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "two").to_string(),
            ))
            .unwrap();

        let (first, second, third, events, alpha_loaded, beta_loaded) = worker.join().unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("one", "two"));
        let error = third.expect("deleted slash skill fails closed");
        assert!(
            error.contains("Failed to load skill beta") && error.contains("Unknown skill: beta"),
            "{error}"
        );
        // Refresh never clears the skill cache, even after a skill is deleted.
        assert!(alpha_loaded && beta_loaded);
        assert_eq!(events.len(), 6, "{events:?}");
        assert!(matches!(
            &events[4],
            Progress::Started { name, target, .. }
                if name == "load_skill" && target == "beta"
        ));
        assert!(matches!(
            &events[5],
            Progress::Finished { error: Some(_), .. }
        ));
    }

    #[test]
    fn model_load_skill_uses_refreshed_catalog_after_turn_start() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = skill_client(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let mut progress = |event| {
                events.push(event);
                Ok(())
            };
            let first = client
                .turn(
                    &[user_message("first")],
                    &tools,
                    |_, _| Ok(()),
                    &mut progress,
                )
                .unwrap();
            let second = client
                .turn(
                    &[user_message("second")],
                    &tools,
                    |_, _| Ok(()),
                    &mut progress,
                )
                .unwrap();
            let loaded = tools.context.borrow().skill_loaded("gamma");
            (first.text, second.text, events, loaded)
        });
        let (request, first) = receive_request(&server);
        assert!(
            !first["tools"].to_string().contains("load_skill"),
            "{first}"
        );
        assert!(
            !first.to_string().contains("Loaded skill guidance"),
            "{first}"
        );
        write_skill(
            dir.path(),
            "gamma",
            "---\ndescription: Gamma\n---\nGAMMA-BODY\n",
        );
        write_skill(
            dir.path(),
            "manual",
            "---\ndescription: Manual\ndisable-model-invocation: true\n---\nMANUAL-BODY\n",
        );
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "one").to_string(),
            ))
            .unwrap();

        let (request, second) = receive_request(&server);
        let tools_text = second["tools"].to_string();
        assert!(tools_text.contains("- gamma: Gamma"), "{second}");
        assert!(!tools_text.contains("- manual"), "{second}");
        assert!(
            second.to_string().contains("Loaded skill guidance"),
            "{second}"
        );
        let calls = json!({"choices":[{"message":{"content":null,"tool_calls":[
            {"id":"call-1","type":"function","function":{"name":"load_skill","arguments":r#"{"name":"gamma"}"#}},
            {"id":"call-2","type":"function","function":{"name":"load_skill","arguments":r#"{"name":"manual"}"#}}
        ]}}]});
        request
            .respond(Response::from_string(calls.to_string()))
            .unwrap();

        let (request, third) = receive_request(&server);
        let rendered = third.to_string();
        assert!(rendered.contains("GAMMA-BODY"), "{third}");
        assert!(rendered.contains("manual-only"), "{third}");
        assert!(!rendered.contains("MANUAL-BODY"), "{third}");
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "two").to_string(),
            ))
            .unwrap();

        let (first, second, events, loaded) = worker.join().unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("one", "two"));
        assert!(loaded);
        assert!(
            events.iter().any(|event| matches!(
                event,
                Progress::Started { name, target, .. }
                    if name == "load_skill" && target == "gamma"
            )),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Progress::Finished { error: Some(_), .. })),
            "{events:?}"
        );
    }

    #[test]
    fn steer_refreshes_skills_mid_turn_and_deleted_slash_fails_closed() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = skill_client(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let steers = tools.steers.clone();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let result = client.turn(
                &[user_message("start")],
                &tools,
                |_, _| Ok(()),
                |event| {
                    events.push(event);
                    Ok(())
                },
            );
            (result.err().map(|error| error.to_string()), events)
        });
        let (request, first) = receive_request(&server);
        assert!(
            !first["tools"].to_string().contains("load_skill"),
            "{first}"
        );
        assert!(
            !first.to_string().contains("Loaded skill guidance"),
            "{first}"
        );

        write_skill(
            dir.path(),
            "beta",
            "---\ndescription: Beta\n---\nBETA-BODY\n",
        );
        steers
            .lock()
            .unwrap()
            .pending
            .push(steer(7, "/beta via steer"));
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "one").to_string(),
            ))
            .unwrap();

        let (request, second) = receive_request(&server);
        let tools_text = second["tools"].to_string();
        assert!(tools_text.contains("load_skill"), "{second}");
        assert!(tools_text.contains("- beta: Beta"), "{second}");
        let rendered = second.to_string();
        assert!(rendered.contains("Loaded skill guidance"), "{second}");
        assert_eq!(rendered.matches("BETA-BODY").count(), 1, "{second}");
        assert!(rendered.contains("/beta via steer"), "{second}");
        std::fs::remove_dir_all(dir.path().join(".agents/skills/beta")).unwrap();
        steers.lock().unwrap().pending.push(steer(8, "/beta late"));
        request
            .respond(Response::from_string(
                final_reply(Api::ChatCompletions, "two").to_string(),
            ))
            .unwrap();

        let (error, events) = worker.join().unwrap();
        let error = error.expect("deleted mid-turn slash skill fails closed");
        assert!(
            error.contains("Failed to load skill beta") && error.contains("Unknown skill: beta"),
            "{error}"
        );
        assert_eq!(events.len(), 5, "{events:?}");
        assert!(matches!(
            &events[0],
            Progress::Steered { reply: Some(text), ids }
                if text == "one" && ids == &vec![7]
        ));
        assert!(matches!(
            &events[3],
            Progress::Started { name, target, .. }
                if name == "load_skill" && target == "beta"
        ));
        assert!(matches!(
            &events[4],
            Progress::Finished { error: Some(_), .. }
        ));
    }

    #[test]
    fn default_user_agent_and_accept_headers_respect_streaming_and_custom_overrides() {
        let expected_ua = concat!("nexi-agent/", env!("CARGO_PKG_VERSION"));

        // Default streaming request sends User-Agent and Accept: text/event-stream.
        let streaming = captured_headers(&bare_provider());
        assert_eq!(header_value(&streaming, "user-agent"), Some(expected_ua));
        assert_eq!(count_of(&streaming, "user-agent"), 1);
        assert_eq!(
            header_value(&streaming, "accept"),
            Some("text/event-stream")
        );
        assert_eq!(count_of(&streaming, "accept"), 1);

        // Non-streaming request sends Accept: application/json.
        let mut non_streaming = bare_provider();
        non_streaming.settings.insert(
            "test".into(),
            serde_json::from_value(json!({"capabilities":{"streaming":"disabled"}})).unwrap(),
        );
        let headers = captured_headers(&non_streaming);
        assert_eq!(header_value(&headers, "user-agent"), Some(expected_ua));
        assert_eq!(header_value(&headers, "accept"), Some("application/json"));
        assert_eq!(count_of(&headers, "accept"), 1);

        // Custom headers override defaults without duplicating.
        let mut custom = bare_provider();
        custom.headers = std::collections::BTreeMap::from([
            ("User-Agent".to_owned(), "custom-agent/2.0".to_owned()),
            (
                "Accept".to_owned(),
                "application/vnd.custom+json".to_owned(),
            ),
        ]);
        let headers = captured_headers(&custom);
        assert_eq!(
            header_value(&headers, "user-agent"),
            Some("custom-agent/2.0")
        );
        assert_eq!(count_of(&headers, "user-agent"), 1);
        assert_eq!(
            header_value(&headers, "accept"),
            Some("application/vnd.custom+json")
        );
        assert_eq!(count_of(&headers, "accept"), 1);
    }

    #[test]
    fn cookie_store_persists_cookies_across_requests() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let client = Llm::new(&provider, "test").unwrap();
        let worker = std::thread::spawn(move || {
            let first = client.complete(&[]).unwrap();
            let second = client.complete(&[]).unwrap();
            (first.text, second.text)
        });

        let req1 = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        req1.respond(
            Response::from_string(json!({"choices":[{"message":{"content":"one"}}]}).to_string())
                .with_header(
                    tiny_http::Header::from_bytes(
                        &b"Set-Cookie"[..],
                        &b"__cflb=affinity-token; Path=/; HttpOnly"[..],
                    )
                    .unwrap(),
                ),
        )
        .unwrap();

        let req2 = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let cookie = req2
            .headers()
            .iter()
            .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("cookie"))
            .map(|h| h.value.as_str().to_owned());
        req2.respond(Response::from_string(
            json!({"choices":[{"message":{"content":"two"}}]}).to_string(),
        ))
        .unwrap();

        assert_eq!(worker.join().unwrap(), ("one".into(), "two".into()));
        assert!(
            cookie
                .as_deref()
                .is_some_and(|value| value.contains("__cflb=affinity-token")),
            "expected persisted cookie, got {cookie:?}"
        );
    }

    #[test]
    fn decompresses_gzip_responses() {
        // gzip -n of `{"choices":[{"message":{"content":"gzip-ok"}}]}`
        const GZIP_BODY: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0x4a, 0xce,
            0xc8, 0xcf, 0x4c, 0x4e, 0x2d, 0x56, 0xb2, 0x8a, 0xae, 0x56, 0xca, 0x4d, 0x2d, 0x2e,
            0x4e, 0x4c, 0x4f, 0x55, 0xb2, 0xaa, 0x56, 0x4a, 0xce, 0xcf, 0x2b, 0x49, 0xcd, 0x2b,
            0x51, 0xb2, 0x52, 0x4a, 0xaf, 0xca, 0x2c, 0xd0, 0xcd, 0xcf, 0x56, 0xaa, 0xad, 0x8d,
            0xad, 0x05, 0x00, 0x22, 0xb1, 0x7f, 0x2b, 0x2f, 0x00, 0x00, 0x00,
        ];
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", server.server_addr());
        let worker = std::thread::spawn(move || Llm::new(&provider, "test").unwrap().complete(&[]));

        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let accept_encoding = req
            .headers()
            .iter()
            .find(|h| {
                h.field
                    .as_str()
                    .as_str()
                    .eq_ignore_ascii_case("accept-encoding")
            })
            .map(|h| h.value.as_str().to_owned());
        req.respond(
            Response::from_data(GZIP_BODY)
                .with_header(
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .unwrap(),
                )
                .with_header(
                    tiny_http::Header::from_bytes(&b"Content-Encoding"[..], &b"gzip"[..]).unwrap(),
                ),
        )
        .unwrap();

        assert_eq!(worker.join().unwrap().unwrap().text, "gzip-ok");
        assert!(
            accept_encoding
                .as_deref()
                .is_some_and(|value| value.contains("gzip")),
            "expected gzip in Accept-Encoding, got {accept_encoding:?}"
        );
    }

    #[test]
    fn read_timeout_allows_active_stream_and_rejects_stalled_stream() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        fn drain_request(socket: &std::net::TcpStream) {
            let mut reader = BufReader::new(socket);
            let mut len = 0usize;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    len = value.parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
        }

        // Active stream: 4 chunks spaced 400ms apart (1.6s total > 1s idle timeout).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut provider = bare_provider();
        provider.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        provider.settings.insert(
            "test".into(),
            ModelSettings {
                advanced: Some(Advanced {
                    request_timeout_secs: Some(1),
                    max_retries: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let client = Llm::new(&provider, "test").unwrap();
        let active_worker = std::thread::spawn(move || client.complete(&[]));
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        drain_request(&socket);
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        for piece in ["a", "b", "c", "d"] {
            std::thread::sleep(Duration::from_millis(400));
            let chunk =
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{piece}\"}}}}]}}\n\n");
            socket.write_all(chunk.as_bytes()).unwrap();
            socket.flush().unwrap();
        }
        socket.write_all(b"data: [DONE]\n\n").unwrap();
        drop(socket);
        assert_eq!(active_worker.join().unwrap().unwrap().text, "abcd");

        // Stalled stream: sends one chunk then pauses past the 1s read timeout.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        provider.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let client = Llm::new(&provider, "test").unwrap();
        let stalled_worker = std::thread::spawn(move || client.complete(&[]));
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        drain_request(&socket);
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n",
            )
            .unwrap();
        socket.flush().unwrap();
        let error = stalled_worker.join().unwrap().err().unwrap();
        let is_timeout = error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
                || cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        }) || format!("{error:#}")
            .to_ascii_lowercase()
            .contains("timed out");
        assert!(is_timeout, "expected timeout error, got: {error:#}");
        drop(socket);
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;
    use crate::config::{Capabilities, ModelSettings, Tristate};
    use std::sync::{Arc, Mutex};
    use tiny_http::{Response, Server};

    const ALIAS: &str = "mcp__docs__0123456789abcdef01234567";

    fn provider(server: &Server, api: Api) -> Provider {
        let mut provider = Provider {
            name: None,
            api,
            base_url: format!("http://{}/v1", server.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };
        provider.settings.insert(
            "test".into(),
            ModelSettings {
                capabilities: Some(Capabilities {
                    streaming: Some(Tristate::Disabled),
                    prompt_caching: Some(Tristate::Enabled),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        provider
    }

    fn attach_mcp(tools: &mut Tools) -> Arc<Mutex<Vec<crate::mcp::manager::SeenInvoke>>> {
        let invoked = Arc::new(Mutex::new(Vec::new()));
        let desc = crate::mcp::manager::ToolDescriptor {
            alias: ALIAS.to_owned(),
            server: "docs".into(),
            tool: "search".into(),
            description: "MCP server `docs`, tool `search`.".into(),
            schema: json!({
                "type":"object",
                "properties":{"q":{"type":"string"}},
                "required":["q"]
            }),
        };
        let catalog = crate::mcp::manager::Catalog {
            generation: 11,
            tools: vec![desc.clone()],
            direct_tools: vec![desc],
            direct_overflow: 0,
            menu: vec![crate::mcp::toolbox::MenuServer {
                name: "docs".into(),
                status: None,
                tools: vec!["search".into()],
            }],
            has_enabled_servers: true,
        };
        tools.mcp = Some(crate::mcp::manager::stub(
            Some(catalog),
            crate::mcp::manager::Outcome::Completed {
                text: "found it".into(),
                is_error: false,
            },
            invoked.clone(),
            Default::default(),
        ));
        invoked
    }

    #[test]
    fn mcp_tools_run_inside_a_turn_on_both_protocols() {
        for api in [Api::ChatCompletions, Api::Responses] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let provider = provider(&server, api);
            let dir = tempfile::tempdir().unwrap();
            let mut tools = Tools::new(dir.path()).unwrap();
            let invoked = attach_mcp(&mut tools);
            let worker = std::thread::spawn(move || {
                Llm::new(&provider, "test")
                    .unwrap()
                    .turn(&[], &tools, |_, _| Ok(()), |_| Ok(()))
                    .map(|reply| reply.text)
            });
            let receive = || {
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("request");
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                (request, body)
            };
            let (request, first) = receive();
            // The provider sees the frozen descriptor with its provenance.
            let advertised = first["tools"].as_array().unwrap().last().unwrap();
            let function = if api == Api::ChatCompletions {
                &advertised["function"]
            } else {
                advertised
            };
            assert_eq!(function["name"], ALIAS, "{api:?}");
            assert_eq!(function["description"], "MCP server `docs`, tool `search`.");
            let key = first["prompt_cache_key"].as_str().unwrap();
            assert!(key.starts_with("nexi-v1-mcp-"), "{key}");
            // Ask for the MCP tool.
            let call = match api {
                Api::ChatCompletions => json!({"choices":[{"message":{"content":null,"tool_calls":[
                    {"id":"call-1","type":"function","function":{"name":ALIAS,"arguments":r#"{"q":"rust"}"#}}
                ]}}]}),
                Api::Responses => json!({"output":[
                    {"type":"function_call","call_id":"call-1","name":ALIAS,"arguments":r#"{"q":"rust"}"#}
                ]}),
            };
            request
                .respond(Response::from_string(call.to_string()))
                .unwrap();

            let (request, second) = receive();
            let output = match api {
                Api::ChatCompletions => {
                    second["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|message| {
                            (message["role"] == "tool" && message["tool_call_id"] == "call-1")
                                .then(|| message["content"].as_str().unwrap().to_owned())
                        })
                }
                Api::Responses => second["input"].as_array().unwrap().iter().find_map(|item| {
                    (item["type"] == "function_call_output" && item["call_id"] == "call-1")
                        .then(|| item["output"].as_str().unwrap().to_owned())
                }),
            };
            assert_eq!(output.as_deref(), Some("found it"), "{api:?}");
            // The frozen map keeps the same tools on the follow-up request.
            assert_eq!(second["tools"], first["tools"]);
            assert_eq!(second["prompt_cache_key"], first["prompt_cache_key"]);
            let final_reply = match api {
                Api::ChatCompletions => json!({"choices":[{"message":{"content":"done"}}]}),
                Api::Responses => json!({"output":[{"type":"message","content":[
                    {"type":"output_text","text":"done"}
                ]}]}),
            };
            request
                .respond(Response::from_string(final_reply.to_string()))
                .unwrap();
            assert_eq!(worker.join().unwrap().unwrap(), "done", "{api:?}");
            let calls = invoked.lock().unwrap().clone();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].generation, 11);
            assert_eq!(calls[0].alias, ALIAS);
            assert_eq!(calls[0].call_id, "call-1");
            assert_eq!(calls[0].request, 1);
        }
    }

    #[test]
    fn a_session_without_mcp_tools_keeps_the_shared_cache_hint() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = provider(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .turn(&[], &tools, |_, _| Ok(()), |_| Ok(()))
                .map(|reply| reply.text)
        });
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("request");
        let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
        assert_eq!(body["prompt_cache_key"], "nexi-v1");
        assert!(!body["tools"].as_array().unwrap().iter().any(|item| {
            item["function"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("mcp__"))
        }));
        request
            .respond(Response::from_string(
                json!({"choices":[{"message":{"content":"plain"}}]}).to_string(),
            ))
            .unwrap();
        assert_eq!(worker.join().unwrap().unwrap(), "plain");
    }

    #[test]
    fn a_guideline_edited_between_turns_replaces_the_earlier_copy() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = provider(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "first rule").unwrap();
        let tools = Tools::new(&root).unwrap();
        let worker = std::thread::spawn(move || {
            let client = Llm::new(&provider, "test").unwrap();
            let mut replies = Vec::new();
            for turn in 0..2 {
                if turn == 1 {
                    std::fs::write(root.join("AGENTS.md"), "second rule").unwrap();
                }
                let reply = client
                    .turn(
                        &[Message::User {
                            text: format!("turn {turn}"),
                            images: vec![],
                        }],
                        &tools,
                        |_, _| Ok(()),
                        |_| Ok(()),
                    )
                    .unwrap();
                replies.push(reply.text);
            }
            replies
        });
        let mut bodies = Vec::new();
        for answer in ["answer 0", "answer 1"] {
            let mut request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("request");
            let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
            bodies.push(body);
            request
                .respond(Response::from_string(
                    json!({"choices":[{"message":{"content":answer}}],
                    "usage":{"total_tokens":2}})
                    .to_string(),
                ))
                .unwrap();
        }
        assert_eq!(worker.join().unwrap(), ["answer 0", "answer 1"]);
        let first = bodies[0].to_string();
        assert!(first.contains("first rule"));
        assert!(!first.contains("workspace_instructions updated"));
        let second = bodies[1].to_string();
        assert!(second.contains("second rule"));
        assert!(
            bodies[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| {
                    item["content"].as_str().is_some_and(|content| {
                        content.starts_with("<workspace_instructions updated=\"true\">")
                            && content.contains("second rule")
                            && content.ends_with("</workspace_instructions>")
                    })
                })
        );
        // The initial context keeps its own bytes so the cached prefix holds.
        assert_eq!(bodies[1]["messages"][1], bodies[0]["messages"][1]);
    }

    #[test]
    fn an_empty_reply_is_nudged_before_the_turn_fails() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = provider(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .turn(&[], &tools, |_, _| Ok(()), |_| Ok(()))
                .map(|reply| reply.text)
        });
        let mut requests = Vec::new();
        for answer in ["", "Here it is"] {
            let mut request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("request");
            let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
            requests.push(body);
            request
                .respond(Response::from_string(
                    json!({"choices":[{"message":{"content":answer}}]}).to_string(),
                ))
                .unwrap();
        }
        assert_eq!(worker.join().unwrap().unwrap(), "Here it is");
        assert_eq!(requests.len(), 2);
        let tail = requests[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(tail["role"], "user");
        assert_eq!(tail["content"], EMPTY_REPLY_NUDGE);
        // The nudge is one extra message; the original request is untouched.
        assert_eq!(
            requests[1]["messages"].as_array().unwrap().len(),
            requests[0]["messages"].as_array().unwrap().len() + 1
        );
    }

    #[test]
    fn repeated_empty_replies_fail_the_turn_with_the_provider_message() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = provider(&server, Api::ChatCompletions);
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .turn(&[], &tools, |_, _| Ok(()), |_| Ok(()))
        });
        // One initial reply plus one per allowed nudge.
        for _ in 0..=EMPTY_REPLY_NUDGES {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("request");
            request
                .respond(Response::from_string(
                    json!({"choices":[{"message":{"content":""}}]}).to_string(),
                ))
                .unwrap();
        }
        let error = worker.join().unwrap().err().expect("the turn fails");
        assert_eq!(format!("{error:#}"), EMPTY_REPLY);
        assert!(
            server
                .recv_timeout(Duration::from_millis(200))
                .unwrap()
                .is_none(),
            "no request follows the last nudge"
        );
    }

    #[test]
    fn root_ends_turn_naturally_and_wakes_on_child_or_background_mail() {
        for wake_with_background in [false, true] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let provider: Provider = serde_json::from_value(json!({
                "api": "chat-completions",
                "models": ["test"],
                "base_url": format!("http://{}/v1", server.server_addr())
            }))
            .unwrap();
            let client = Llm::new(&provider, "test").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let team = crate::team::Team::new(client.clone(), dir.path().into());
            team.root()
                .call("spawn_agent", &json!({"name": "worker", "task": "hold"}))
                .unwrap();
            let child_req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .expect("child request");

            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let (wake_tx, wake_rx) = std::sync::mpsc::channel();
            let worker_team = team.clone();
            let worker_dir = dir.path().to_path_buf();
            let worker = std::thread::spawn(move || {
                let mut tools = Tools::new(&worker_dir).unwrap();
                tools.member = Some(worker_team.root());
                let first_replay = std::cell::RefCell::new(Vec::new());
                let mut first_events = Vec::new();
                let first_reply = client
                    .turn_with_usage(
                        &[Message::User {
                            text: "run checks".into(),
                            images: vec![],
                        }],
                        &tools,
                        |delta, _, _| {
                            if !delta.is_empty() {
                                first_replay
                                    .borrow_mut()
                                    .push((Some(delta.to_owned()), None));
                            }
                            Ok(())
                        },
                        |event| {
                            first_events.push(format!("{event:?}"));
                            first_replay.borrow_mut().push((None, Some(event)));
                            Ok(())
                        },
                        |_, _, _| Ok(()),
                    )
                    .unwrap();
                done_tx
                    .send((first_reply.text.clone(), first_events))
                    .unwrap();
                wake_rx.recv().unwrap();
                let second_replay = std::cell::RefCell::new(Vec::new());
                let second_reply = client
                    .turn_with_usage(
                        &[],
                        &tools,
                        |delta, _, _| {
                            if !delta.is_empty() {
                                second_replay
                                    .borrow_mut()
                                    .push((Some(delta.to_owned()), None));
                            }
                            Ok(())
                        },
                        |event| {
                            second_replay.borrow_mut().push((None, Some(event)));
                            Ok(())
                        },
                        |_, _, _| Ok(()),
                    )
                    .unwrap();
                (
                    first_reply,
                    first_replay.into_inner(),
                    second_reply,
                    second_replay.into_inner(),
                )
            });

            let receive = || {
                let mut req = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .expect("supervisor request");
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                (req, body)
            };

            // Round 1 runs a tool so there is an earlier activity group.
            let (req1, _) = receive();
            req1.respond(Response::from_string(
                json!({
                    "choices": [{
                        "message": {
                            "tool_calls": [{
                                "id": "call-1",
                                "type": "function",
                                "function": {"name": "list_agents", "arguments": "{}"}
                            }]
                        }
                    }]
                })
                .to_string(),
            ))
            .unwrap();

            // Round 2 streams a text-only status update while the child is still active.
            let (req2, _) = receive();
            let status_text = "Verification is still running.";
            let sse = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices": [{"delta": {"content": status_text}}]})
            );
            req2.respond(Response::from_string(sse).with_header(
                tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
            ))
            .unwrap();

            // Root ends the turn immediately without blocking in Status::Waiting.
            let (first_text, first_events) = done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(first_text, status_text);
            assert_ne!(team.snapshot(0)[0].status, crate::team::Status::Waiting);
            assert!(
                !first_events.iter().any(|item| item.contains("Superseded")),
                "unexpected Superseded: {first_events:?}"
            );

            // Wake idle root with either a background command completion or child completion.
            if wake_with_background {
                team.background_completed(
                    crate::team::ROOT_NAME,
                    "Background command cmd-1 completed".into(),
                );
            } else {
                child_req
                    .respond(Response::from_string(
                        json!({"choices": [{"message": {"content": "child finished"}}]})
                            .to_string(),
                    ))
                    .unwrap();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !team.pending_mail() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected pending mail"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            wake_tx.send(()).unwrap();

            let (req3, body3) = receive();
            let messages3 = body3["messages"].as_array().unwrap();
            let assistant_pos = messages3
                .iter()
                .position(|m| m["role"] == "assistant" && m["content"] == status_text)
                .unwrap_or_else(|| panic!("missing committed assistant text in {body3}"));
            let expected_mail = if wake_with_background {
                "Background command cmd-1 completed"
            } else {
                "child finished"
            };
            let mail_pos = messages3
                .iter()
                .position(|m| {
                    m["role"] == "user"
                        && m["content"]
                            .as_str()
                            .is_some_and(|c| c.contains(expected_mail))
                })
                .unwrap_or_else(|| panic!("missing team updates in {body3}"));
            assert!(assistant_pos < mail_pos, "{body3}");

            let final_text = "All checks passed.";
            req3.respond(Response::from_string(
                json!({"choices": [{"message": {"content": final_text}}]}).to_string(),
            ))
            .unwrap();

            let (first_reply, first_replay, second_reply, second_replay) = worker.join().unwrap();
            team.close();
            assert_eq!(second_reply.text, final_text);

            // Replay turn 1 into Chat + Renderer and verify NO Thinking… row shows.
            let mut chat = crate::chat::Chat::default();
            chat.waiting = true;
            chat.messages.push(('›', "run checks".into()));
            for (delta, event) in first_replay {
                if let Some(delta) = delta {
                    chat.append_delta(&delta);
                }
                if let Some(event) = event {
                    chat.progress(event);
                }
            }
            chat.finish(Ok(first_reply));
            assert!(!chat.waiting);
            assert!(!chat.is_waiting_row());
            let mut renderer = crate::view::Renderer::default();
            let idle_plain = crate::team::strip_ansi(renderer.render(&mut chat, (100, 30)));
            assert!(!idle_plain.contains("Thinking…"), "{idle_plain}");
            assert!(
                idle_plain.contains(&format!("● {status_text}")),
                "{idle_plain}"
            );

            // Replay woken turn 2 into Chat + Renderer and verify a NEW activity group opens.
            chat.waiting = true;
            for (delta, event) in second_replay {
                if let Some(delta) = delta {
                    chat.append_delta(&delta);
                }
                if let Some(event) = event {
                    chat.progress(event);
                }
            }
            chat.finish(Ok(second_reply));

            // Message 0: user, 1: first activity group, 2: commentary, 3: NEW activity group.
            assert_eq!(chat.messages[0].0, '›');
            assert_eq!(chat.messages[1].0, '◆');
            assert_eq!(chat.messages[2], ('●', status_text.into()));
            assert_eq!(chat.messages[3].0, '◆');
            assert_eq!(chat.activities[&1].actions.len(), 1);
            assert_eq!(chat.activities[&1].actions[0].name, "list_agents");
            if wake_with_background {
                assert_eq!(chat.activities[&3].actions[0].name, "receive_mail");
                assert_eq!(chat.activities[&3].actions[0].target, "background command");
            } else {
                assert_eq!(chat.activities[&3].actions[0].name, "complete_agent");
                assert_eq!(chat.activities[&3].actions[0].target, "supervisor/worker");
            }
            let plain = crate::team::strip_ansi(renderer.render(&mut chat, (100, 30)));
            assert!(plain.contains(&format!("◦ {status_text}")), "{plain}");
            assert!(plain.contains(&format!("● {final_text}")), "{plain}");
        }
    }

    #[test]
    fn mail_arriving_during_streaming_preserves_text_and_opens_new_activity() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", listener.local_addr().unwrap())
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let team = crate::team::Team::new(client.clone(), dir.path().into());
        let (delta_tx, delta_rx) = std::sync::mpsc::channel();

        let worker_team = team.clone();
        let worker_dir = dir.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let mut tools = Tools::new(&worker_dir).unwrap();
            tools.member = Some(worker_team.root());
            let mut events = Vec::new();
            let reply = client
                .turn(
                    &[Message::User {
                        text: "status?".into(),
                        images: vec![],
                    }],
                    &tools,
                    |delta, _| {
                        if !delta.is_empty() {
                            let _ = delta_tx.send(delta.to_owned());
                        }
                        Ok(())
                    },
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });

        let read_request = |listener: &TcpListener| {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(val) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = val.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_len];
            std::io::Read::read_exact(&mut reader, &mut body).unwrap();
            (socket, serde_json::from_slice::<Value>(&body).unwrap())
        };

        // Round 1: stream chunk 1, deliver background mail mid-stream, then finish SSE.
        let (mut sock1, _) = read_request(&listener);
        write!(
            sock1,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        let chunk1 = format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": "Streaming now"}}]})
        );
        write!(sock1, "{:x}\r\n{chunk1}\r\n", chunk1.len()).unwrap();
        sock1.flush().unwrap();

        assert_eq!(
            delta_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            "Streaming now"
        );
        team.background_completed(
            crate::team::ROOT_NAME,
            "Background command cmd-9 completed".into(),
        );
        let chunk2 = "data: [DONE]\n\n";
        write!(sock1, "{:x}\r\n{chunk2}\r\n0\r\n\r\n", chunk2.len()).unwrap();
        sock1.flush().unwrap();
        drop(sock1);

        // Round 2: must see both the streamed assistant message and the background mail.
        let (mut sock2, body2) = read_request(&listener);
        let messages2 = body2["messages"].as_array().unwrap();
        let assistant_pos = messages2
            .iter()
            .position(|m| m["role"] == "assistant" && m["content"] == "Streaming now")
            .unwrap_or_else(|| panic!("missing streamed text in {body2}"));
        let mail_pos = messages2
            .iter()
            .position(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("Background command cmd-9 completed"))
            })
            .unwrap_or_else(|| panic!("missing background mail in {body2}"));
        assert!(assistant_pos < mail_pos, "{body2}");

        let resp2 = json!({"choices": [{"message": {"content": "Done after mail."}}]}).to_string();
        write!(
            sock2,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{resp2}",
            resp2.len()
        )
        .unwrap();
        drop(sock2);

        let (reply, events) = worker.join().unwrap();
        team.close();
        assert_eq!(reply.text, "Done after mail.");
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], Progress::Commentary("Streaming now".into()));
        assert_eq!(events[1], Progress::Received("background command".into()));

        let mut chat = crate::chat::Chat::default();
        chat.waiting = true;
        chat.messages.push(('›', "status?".into()));
        chat.append_delta("Streaming now");
        for event in events {
            chat.progress(event);
        }
        chat.finish(Ok(reply));
        assert_eq!(chat.messages[1], ('●', "Streaming now".into()));
        assert_eq!(chat.messages[2].0, '◆');
        assert_eq!(chat.activities[&2].actions[0].name, "receive_mail");
        assert_eq!(chat.messages[3], ('●', "Done after mail.".into()));
    }

    #[test]
    fn mid_turn_model_switch_hands_off_round_one_tool_output() {
        let server_a = Server::http("127.0.0.1:0").unwrap();
        let server_b = Server::http("127.0.0.1:0").unwrap();
        let provider_a = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server_a.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["model-a".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };
        let provider_b = Provider {
            name: None,
            api: Api::Responses,
            base_url: format!("http://{}/v1", server_b.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["model-b".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "handoff-sentinel-42").unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let pending = tools.pending_client.clone();
        let client_a = Llm::new(&provider_a, "model-a").unwrap();
        let client_b = Llm::new(&provider_b, "model-b").unwrap();

        let worker = std::thread::spawn(move || {
            let mut active = client_a;
            active.turn_with_usage_mut(
                &[Message::User {
                    text: "read note.txt and finish".into(),
                    images: vec![],
                }],
                &tools,
                |_, _, _| Ok(()),
                |_| Ok(()),
                |_, _, _| Ok(()),
            )
        });

        let req_a = server_a
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let tool_reply = json!({
            "choices": [{
                "message": {
                    "content": "reading note",
                    "tool_calls": [{
                        "id": "call-1",
                        "type": "function",
                        "function": {
                            "name": "read",
                            "arguments": json!({"path": "note.txt"}).to_string()
                        }
                    }]
                }
            }]
        });
        // Queue the switch while round 1 is still in flight so round 2's
        // apply_pending_client is guaranteed to observe client_b.
        pending.lock().unwrap().replace(client_b);
        req_a
            .respond(Response::from_string(tool_reply.to_string()))
            .unwrap();

        let mut req_b = server_b
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(req_b.url(), "/v1/responses");
        let body_b: Value = serde_json::from_reader(req_b.as_reader()).unwrap();
        assert_eq!(body_b["model"], "model-b");
        let serialized = body_b["input"].to_string();
        assert!(!serialized.contains("turn_handoff"), "{serialized}");
        assert!(serialized.contains("function_call"), "{serialized}");
        assert!(serialized.contains("function_call_output"), "{serialized}");
        assert!(serialized.contains("handoff-sentinel-42"), "{serialized}");

        let reply_b = json!({
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "finished on model-b"}]
            }]
        });
        req_b
            .respond(Response::from_string(reply_b.to_string()))
            .unwrap();

        let reply = worker.join().unwrap().unwrap();
        assert_eq!(reply.text, "finished on model-b");
    }

    #[test]
    fn mid_turn_provider_shrink_compacts_before_next_round() {
        let server_a = Server::http("127.0.0.1:0").unwrap();
        let server_b = Server::http("127.0.0.1:0").unwrap();
        let provider_a = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server_a.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["model-a".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };
        let provider_b = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server_b.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["model-b".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };

        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let pending = tools.pending_client.clone();
        // Seed enough prior context so the smaller window triggers compaction.
        tools
            .context
            .borrow_mut()
            .ingest(
                &Message::User {
                    text: "earlier ".repeat(2_000),
                    images: vec![],
                },
                &[],
            )
            .unwrap();
        tools
            .context
            .borrow_mut()
            .ingest(&Message::Assistant("answer ".repeat(2_000)), &[])
            .unwrap();

        let client_a = Llm::new(&provider_a, "model-a").unwrap();
        let client_b = Llm::new(&provider_b, "model-b")
            .unwrap()
            .with_compaction_headroom(&tools, 1_024);

        let worker = std::thread::spawn(move || {
            let mut active = client_a;
            tools.set_pending_client(client_b);
            active.turn_with_usage_mut(
                &[Message::User {
                    text: "continue".into(),
                    images: vec![],
                }],
                &tools,
                |_, _, _| Ok(()),
                |_| Ok(()),
                |_, _, _| Ok(()),
            )
        });
        drop(pending);

        let mut compact_req = server_b
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let compact_body: Value = serde_json::from_reader(compact_req.as_reader()).unwrap();
        assert!(
            compact_body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        compact_req
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"shrunk summary"}}],
                    "usage":{"prompt_tokens":1000,"completion_tokens":10,"total_tokens":1010}
                })
                .to_string(),
            ))
            .unwrap();

        let mut next_req = server_b
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let next_body: Value = serde_json::from_reader(next_req.as_reader()).unwrap();
        assert_eq!(next_body["model"], "model-b");
        assert!(next_body["messages"].to_string().contains("shrunk summary"));
        next_req
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"ok after compact"}}],
                    "usage":{"prompt_tokens":500,"completion_tokens":10,"total_tokens":510}
                })
                .to_string(),
            ))
            .unwrap();

        assert!(server_a.try_recv().unwrap().is_none());
        let reply = worker.join().unwrap().unwrap();
        assert_eq!(reply.text, "ok after compact");
    }

    #[test]
    fn failed_round_preserves_completed_tool_rounds_while_pre_round_error_rolls_back() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };
        let config = Config {
            max_retries: 0,
            ..Default::default()
        };

        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        let file = dir.path().join("work.txt");
        std::fs::write(&file, "TOOL-WORK-SENTINEL").unwrap();

        let client = Llm::with_config(&provider, "test", &config).unwrap();
        let mut tools = Tools::new(dir.path()).unwrap();
        tools.context.get_mut().attach(&journal).unwrap();

        let worker_client = client.clone();
        let worker_journal = journal.clone();
        let worker_dir = dir.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let err1 = worker_client.turn(
                &[Message::User {
                    text: "permanent pre-round".into(),
                    images: vec![],
                }],
                &tools,
                |_, _| Ok(()),
                |_| Ok(()),
            );
            assert!(err1.is_err());
            assert_eq!(tools.context.borrow().len(), 1);
            let mut probe = worker_client.request(&tools).unwrap();
            tools
                .context
                .borrow_mut()
                .project(&worker_client, &tools, &mut probe)
                .unwrap();
            assert!(
                !probe["messages"]
                    .to_string()
                    .contains("permanent pre-round")
            );

            let err2 = worker_client.turn(
                &[Message::User {
                    text: "transient pre-round".into(),
                    images: vec![],
                }],
                &tools,
                |_, _| Ok(()),
                |_| Ok(()),
            );
            assert!(err2.is_err());
            let mut probe2 = worker_client.request(&tools).unwrap();
            tools
                .context
                .borrow_mut()
                .project(&worker_client, &tools, &mut probe2)
                .unwrap();
            assert!(
                probe2["messages"]
                    .to_string()
                    .contains("transient pre-round")
            );

            let err3 = worker_client.turn(
                &[Message::User {
                    text: "do tool work".into(),
                    images: vec![],
                }],
                &tools,
                |_, _| Ok(()),
                |_| Ok(()),
            );
            assert!(err3.is_err());
            let mut restored = Tools::new(&worker_dir).unwrap();
            restored.context.get_mut().attach(&worker_journal).unwrap();
            let mut body = worker_client.request(&restored).unwrap();
            restored
                .context
                .borrow_mut()
                .project(&worker_client, &restored, &mut body)
                .unwrap();
            let rendered = body["messages"].to_string();
            assert!(!rendered.contains("permanent pre-round"), "{rendered}");
            assert!(rendered.contains("transient pre-round"), "{rendered}");
            assert!(rendered.contains("do tool work"), "{rendered}");
            assert!(rendered.contains("TOOL-WORK-SENTINEL"), "{rendered}");
        });

        let req0 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req0.respond(
            Response::from_string(r#"{"error":{"message":"bad request"}}"#).with_status_code(400),
        )
        .unwrap();

        let req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req1.respond(
            Response::from_string(r#"{"error":{"message":"temporarily unavailable"}}"#)
                .with_status_code(503),
        )
        .unwrap();

        let req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req2.respond(Response::from_string(
            json!({
                "choices": [{
                    "message": {
                        "tool_calls": [{
                            "id": "call-work",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": json!({"path": "work.txt"}).to_string()
                            }
                        }]
                    }
                }]
            })
            .to_string(),
        ))
        .unwrap();

        let req3 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req3.respond(
            Response::from_string(r#"{"error":{"message":"temporarily unavailable"}}"#)
                .with_status_code(503),
        )
        .unwrap();

        worker.join().unwrap();
    }

    #[test]
    fn failed_wake_for_mail_turn_preserves_drained_team_mail() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider = Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: format!("http://{}/v1", server.server_addr()),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        };
        let config = Config {
            max_retries: 0,
            ..Default::default()
        };

        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        let client = Llm::with_config(&provider, "test", &config).unwrap();
        let team = crate::team::Team::new(client.clone(), dir.path().into());
        team.send(None, 0, "BACKGROUND-MAIL-SENTINEL").unwrap();

        let worker_client = client.clone();
        let worker_dir = dir.path().to_path_buf();
        let worker_journal = journal.clone();
        let worker = std::thread::spawn(move || {
            let mut tools = Tools::new(&worker_dir).unwrap();
            tools.context.get_mut().attach(&worker_journal).unwrap();
            tools.member = Some(team.root());
            let err = worker_client.turn(&[], &tools, |_, _| Ok(()), |_| Ok(()));
            assert!(err.is_err());

            let mut restored = Tools::new(&worker_dir).unwrap();
            restored.context.get_mut().attach(&worker_journal).unwrap();
            let mut body = worker_client.request(&restored).unwrap();
            restored
                .context
                .borrow_mut()
                .project(&worker_client, &restored, &mut body)
                .unwrap();
            let rendered = body["messages"].to_string();
            assert!(rendered.contains("BACKGROUND-MAIL-SENTINEL"), "{rendered}");
            assert!(rendered.contains("<team_updates>"), "{rendered}");
        });

        let req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req.respond(
            Response::from_string(r#"{"error":{"message":"temporarily unavailable"}}"#)
                .with_status_code(503),
        )
        .unwrap();

        worker.join().unwrap();
    }
}
