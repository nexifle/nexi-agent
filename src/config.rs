use crate::llm::Api;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub default_model: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_overrides: BTreeMap<String, Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_auto_compact_token_limit: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_auto_compact_token_limit_scope: Option<CompactScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_post_turn_compact_threshold_percent: Option<CompactPercent>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, Provider>,
    /// Scratch slot used by [`Config::model_settings_mut`] when the caller asks
    /// for a provider that is not configured: the returned settings have no home
    /// in the map, so they live here instead of panicking. Never serialized, and
    /// ignored by equality, which only compares the real configuration.
    ///
    /// Crate visible only because `Config { …, ..Config::default() }` literals in
    /// sibling modules need to see every field; it is not part of the public
    /// configuration API and no other module writes to it.
    #[serde(skip)]
    pub(crate) scratch: ModelSettings,
}

/// Equality ignores the private scratch slot: it only ever holds a discarded
/// edit and is not part of the configuration on disk.
impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        self.default_model == other.default_model
            && self.effort_overrides == other.effort_overrides
            && self.providers == other.providers
            && self.model_auto_compact_token_limit == other.model_auto_compact_token_limit
            && self.model_auto_compact_token_limit_scope
                == other.model_auto_compact_token_limit_scope
            && self.model_post_turn_compact_threshold_percent
                == other.model_post_turn_compact_threshold_percent
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactScope {
    #[default]
    Total,
    Input,
}

const DEFAULT_POST_TURN_COMPACT_PERCENT: u8 = 80;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u8")]
pub struct CompactPercent(u8);

impl TryFrom<u8> for CompactPercent {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0..=100 => Ok(Self(value)),
            _ => Err("model_post_turn_compact_threshold_percent must be between 0 and 100"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Compaction {
    pub limit: Option<u64>,
    pub scope: CompactScope,
    pub post_turn_percent: Option<u8>,
}

pub fn supports_effort(settings: Option<&ModelSettings>, level: Effort) -> bool {
    settings.and_then(|s| s.thinking.as_ref()).is_none_or(|t| {
        t.support != Some(Tristate::Disabled)
            && t.efforts
                .as_ref()
                .is_none_or(|levels| levels.contains(&level))
            && t.mapping.get(&level) != Some(&EffortValue::Unsupported)
    })
}

impl Config {
    /// Resolve logical levels against the current mapping without changing provider defaults.
    pub fn with_efforts(&self) -> Self {
        let mut runtime = self.clone();
        for (id, level) in &self.effort_overrides {
            if let Some((key, model)) = id.split_once('/')
                && self.select(Some(id)).is_ok()
                && supports_effort(self.model_settings(key, model), *level)
            {
                runtime
                    .model_settings_mut(key, model)
                    .thinking
                    .get_or_insert_default()
                    .default_effort = Some(*level);
            }
        }
        runtime
    }

    /// Edit only the selected key in the latest file, preserving comments and other CLI edits.
    pub fn save_choice(&self, path: &Path, effort_model: Option<&str>) -> Result<()> {
        use toml_edit::{DocumentMut, Item, Table, Value};
        let resolved = path.canonicalize()?;
        let path = resolved.as_path();
        let directory = fs::File::open(path.parent().context("Missing config directory")?)?;
        directory.lock()?;
        let mut doc = fs::read_to_string(path)?
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Invalid TOML in configuration"))?;
        let set = |slot: &mut Item, value: &str| {
            let mut next = Value::from(value);
            if let Some(previous) = slot.as_value() {
                *next.decor_mut() = previous.decor().clone();
            }
            *slot = Item::Value(next);
        };
        if let Some(id) = effort_model {
            let item = doc
                .entry("effort_overrides")
                .or_insert(Item::Table(Table::new()));
            let table = item
                .as_table_like_mut()
                .context("Expected an effort_overrides table")?;
            if let Some(level) = self.effort_overrides.get(id) {
                set(table.entry(id).or_insert(Item::None), level.as_str());
            } else {
                table.remove(id);
            }
        } else {
            set(&mut doc["default_model"], &self.default_model);
        }
        let text = doc.to_string();
        let updated: Config =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid configuration"))?;
        updated.validate()?;
        Self::save_text(path, &text)
    }

    pub(crate) fn compaction(&self) -> Compaction {
        let limit = self.model_auto_compact_token_limit.map(NonZeroU64::get);
        let post_turn_percent = match self.model_post_turn_compact_threshold_percent {
            Some(CompactPercent(0)) => None,
            Some(CompactPercent(percent)) => Some(percent),
            None if limit.is_none() => Some(DEFAULT_POST_TURN_COMPACT_PERCENT),
            None => None,
        };
        Compaction {
            limit,
            scope: self
                .model_auto_compact_token_limit_scope
                .unwrap_or_default(),
            post_turn_percent,
        }
    }
}

/// Field order matters for serialization: values (`name` … `models`) are declared
/// before the maps because TOML requires every plain value of a table to come
/// before its sub-tables.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// Display name. `None` (or blank) means "use the provider map key".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub api: Api,
    pub base_url: String,
    /// Inline secret. `api_key_env` wins when both are present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, ModelSettings>,
}

/// Optional per-model configuration. Every field is additive: a model without a
/// `settings` entry keeps the provider defaults.
///
/// Field order matters for serialization: TOML requires every plain value of a
/// table to come before its sub-tables, so the scalars, vectors and options come
/// first and the table-valued fields (`thinking`, `capabilities`, `pricing`,
/// `advanced`) are last.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    /// Label shown in the UI. `None` (or blank) means "use the model id".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `None` means enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Per-model protocol override. `None` inherits the provider's `api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<Api>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<NonZeroU64>,
    /// Output limit sent with every request. `None` means `Auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_output_tokens: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<Vec<Modality>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advanced: Option<Advanced>,
}

/// Content kinds a model accepts or produces.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
    File,
}

/// Ordered reasoning effort levels, from off to maximum.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 7] = [
        Effort::Off,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    /// Position in [`Effort::ALL`], starting at `0` for `Off`. The model detail
    /// pages order their select rows with it.
    #[allow(dead_code, reason = "used by the model detail pages")]
    pub fn ordinal(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Minimal => 1,
            Self::Low => 2,
            Self::Medium => 3,
            Self::High => 4,
            Self::XHigh => 5,
            Self::Max => 6,
        }
    }

    /// Human readable label for the effort selects. The wire spelling is
    /// [`Effort::as_str`].
    #[allow(dead_code, reason = "used by the effort selects")]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "XHigh",
            Self::Max => "Max",
        }
    }

    /// Configuration spelling (`off` … `xhigh` … `max`), the inverse of the
    /// serde representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Case-insensitive parse of the configuration spelling.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == value)
    }
}

/// Three-state optional switch. `Auto` leaves the decision to the provider.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tristate {
    Auto,
    Enabled,
    Disabled,
}

impl Tristate {
    /// `Auto` and `Enabled` mean "on"; only `Disabled` turns a feature off.
    #[allow(
        dead_code,
        reason = "used by the capability rows and the request wiring"
    )]
    pub fn resolve(self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// One entry of a thinking effort mapping: what a provider expects for an
/// effort, or an explicit refusal.
#[derive(Clone, Debug, PartialEq)]
pub enum EffortValue {
    String(String),
    Tokens(u64),
    Bool(bool),
    /// Do not send a thinking payload for this effort.
    Omit,
    /// The provider does not support thinking at this effort.
    Unsupported,
}

impl EffortValue {
    /// Value column of the effort mapping page.
    #[allow(dead_code, reason = "used by the effort mapping page")]
    pub fn label(&self) -> String {
        match self {
            Self::String(text) => text.clone(),
            Self::Tokens(tokens) => tokens.to_string(),
            Self::Bool(flag) => flag.to_string(),
            Self::Omit => "Omit".to_owned(),
            Self::Unsupported => "Unsupported".to_owned(),
        }
    }
}

impl Serialize for EffortValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::String(text) => serializer.serialize_str(text),
            Self::Tokens(tokens) => serializer.serialize_u64(*tokens),
            Self::Bool(flag) => serializer.serialize_bool(*flag),
            Self::Omit => serializer.serialize_str("omit"),
            Self::Unsupported => serializer.serialize_str("unsupported"),
        }
    }
}

impl<'de> Deserialize<'de> for EffortValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ValueVisitor;

        impl de::Visitor<'_> for ValueVisitor {
            type Value = EffortValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string, an integer or a boolean")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(match value {
                    "omit" => EffortValue::Omit,
                    "unsupported" => EffortValue::Unsupported,
                    other => EffortValue::String(other.to_owned()),
                })
            }

            fn visit_bool<E: de::Error>(self, flag: bool) -> Result<Self::Value, E> {
                Ok(EffortValue::Bool(flag))
            }

            fn visit_u64<E: de::Error>(self, tokens: u64) -> Result<Self::Value, E> {
                Ok(EffortValue::Tokens(tokens))
            }

            fn visit_i64<E: de::Error>(self, tokens: i64) -> Result<Self::Value, E> {
                u64::try_from(tokens)
                    .map(EffortValue::Tokens)
                    .map_err(|_| E::custom("token budget must not be negative"))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

/// How a model exposes reasoning. `mapping` stays last: it is a sub-table.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Thinking {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<Effort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<RequestFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mapping: BTreeMap<Effort, EffortValue>,
}

/// Wire shape of the thinking payload. `Custom` carries a dotted JSON path such
/// as `thinking.budget_tokens`.
#[derive(Clone, Debug, PartialEq)]
pub enum RequestFormat {
    Auto,
    ReasoningEffort,
    ReasoningEffortNested,
    ThinkingBudget,
    Custom(String),
}

impl RequestFormat {
    /// Tag written to the configuration; `Custom` keeps its path behind
    /// `custom:` so the value stays a plain TOML string.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::ReasoningEffort => "reasoning-effort",
            Self::ReasoningEffortNested => "reasoning-effort-nested",
            Self::ThinkingBudget => "thinking-budget",
            Self::Custom(path) => path,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Some(match value {
            "auto" => Self::Auto,
            "reasoning-effort" => Self::ReasoningEffort,
            "reasoning-effort-nested" => Self::ReasoningEffortNested,
            "thinking-budget" => Self::ThinkingBudget,
            other => {
                let path = other.strip_prefix("custom:")?.trim();
                if path.is_empty() {
                    return None;
                }
                Self::Custom(path.to_owned())
            }
        })
    }
}

impl Serialize for RequestFormat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Custom(path) => serializer.serialize_str(&format!("custom:{path}")),
            other => serializer.serialize_str(other.as_str()),
        }
    }
}

impl<'de> Deserialize<'de> for RequestFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormatVisitor;

        impl<'de> de::Visitor<'de> for FormatVisitor {
            type Value = RequestFormat;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "one of `auto`, `reasoning-effort`, `reasoning-effort-nested`, \
                     `thinking-budget` or `custom:<dotted.path>`",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                RequestFormat::parse(value).ok_or_else(|| {
                    E::custom(format!(
                        "unknown request format '{value}' (use auto, reasoning-effort, \
                         reasoning-effort-nested, thinking-budget or custom:<dotted.path>)"
                    ))
                })
            }

            /// Accepts the externally tagged form `{ custom = "thinking.budget_tokens" }`
            /// for hand written configurations.
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut path = None;
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if key != "custom" {
                        return Err(de::Error::unknown_field(&key, &["custom"]));
                    }
                    path = Some(value);
                }
                match path {
                    Some(path) if !path.trim().is_empty() => Ok(RequestFormat::Custom(path)),
                    _ => Err(de::Error::custom(
                        "custom request format needs a dotted path such as thinking.budget_tokens",
                    )),
                }
            }
        }

        deserializer.deserialize_any(FormatVisitor)
    }
}

/// Thinking token budget: provider default, or a fixed number of tokens.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Budget {
    Auto,
    Fixed(NonZeroU64),
}

impl Budget {
    /// Fixed token count, when one is configured.
    pub fn tokens(self) -> Option<u64> {
        match self {
            Self::Auto => None,
            Self::Fixed(tokens) => Some(tokens.get()),
        }
    }
}

impl Serialize for Budget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Fixed(tokens) => serializer.serialize_u64(tokens.get()),
        }
    }
}

impl<'de> Deserialize<'de> for Budget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BudgetVisitor;

        impl de::Visitor<'_> for BudgetVisitor {
            type Value = Budget;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("`auto` or a positive token count")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "auto" {
                    Ok(Budget::Auto)
                } else {
                    Err(E::custom(format!(
                        "unknown thinking budget '{value}' (use `auto` or a token count)"
                    )))
                }
            }

            fn visit_u64<E: de::Error>(self, tokens: u64) -> Result<Self::Value, E> {
                NonZeroU64::new(tokens)
                    .map(Budget::Fixed)
                    .ok_or_else(|| E::custom("thinking budget must be greater than zero"))
            }

            fn visit_i64<E: de::Error>(self, tokens: i64) -> Result<Self::Value, E> {
                u64::try_from(tokens)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .map(Budget::Fixed)
                    .ok_or_else(|| E::custom("thinking budget must be greater than zero"))
            }
        }

        deserializer.deserialize_any(BudgetVisitor)
    }
}

/// What a model can do beyond plain text completion.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_message: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<Tristate>,
}

/// Published prices in USD per million tokens.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

/// Per-model request tuning. Scalars first, sub-tables last.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Advanced {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_params: BTreeMap<String, toml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<Compatibility>,
}

/// Protocol quirks that cannot be derived from `api`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_mode: Option<Tristate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_empty_system: Option<Tristate>,
}

/// Provider identifiers are lowercase slugs: `[a-z0-9-]+` without a leading or
/// trailing dash.
#[allow(dead_code, reason = "called from Config::validate and its tests")]
fn valid_provider_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('-')
        && !key.ends_with('-')
        && key.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// Environment variable names follow `^[A-Za-z_][A-Za-z0-9_]*$`.
#[allow(dead_code, reason = "called from Config::validate and its tests")]
fn valid_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// Cross-field rules for one model's settings. Every message starts with the
/// provider and model it refers to so the wizard can show it unchanged.
#[allow(dead_code, reason = "called from Config::validate and its tests")]
fn validate_settings(provider: &str, model: &str, settings: &ModelSettings) -> Result<()> {
    if let (Some(max_input), Some(window)) = (settings.max_input_tokens, settings.context_window) {
        ensure!(
            max_input <= window,
            "provider '{provider}' model '{model}': max_input_tokens must not exceed context_window"
        );
    }
    if let (Some(max_output), Some(window)) = (settings.max_output_tokens, settings.context_window)
    {
        ensure!(
            max_output <= window,
            "provider '{provider}' model '{model}': max_output_tokens must not exceed context_window"
        );
    }
    if let (Some(default_output), Some(max_output)) =
        (settings.default_output_tokens, settings.max_output_tokens)
    {
        ensure!(
            default_output <= max_output,
            "provider '{provider}' model '{model}': default_output_tokens must not exceed max_output_tokens"
        );
    }
    if let Some(thinking) = &settings.thinking
        && let Some(efforts) = &thinking.efforts
    {
        if let Some(default_effort) = thinking.default_effort {
            ensure!(
                efforts.contains(&default_effort),
                "provider '{provider}' model '{model}': default_effort '{}' is not one of the supported efforts",
                default_effort.as_str()
            );
        }
        for effort in thinking.mapping.keys() {
            ensure!(
                efforts.contains(effort),
                "provider '{provider}' model '{model}': thinking mapping for '{}' has no supported effort",
                effort.as_str()
            );
        }
    }
    if let Some(advanced) = &settings.advanced {
        if let Some(temperature) = advanced.temperature {
            ensure!(
                (0.0..=2.0).contains(&temperature),
                "provider '{provider}' model '{model}': temperature must be between 0.0 and 2.0"
            );
        }
        if let Some(top_p) = advanced.top_p {
            ensure!(
                (0.0..=1.0).contains(&top_p),
                "provider '{provider}' model '{model}': top_p must be between 0.0 and 1.0"
            );
        }
    }
    if let Some(pricing) = &settings.pricing {
        for (field, value) in [
            ("input_per_million", pricing.input_per_million),
            ("output_per_million", pricing.output_per_million),
            ("cache_read_per_million", pricing.cache_read_per_million),
            ("cache_write_per_million", pricing.cache_write_per_million),
        ] {
            if let Some(value) = value {
                ensure!(
                    value.is_finite() && value >= 0.0,
                    "provider '{provider}' model '{model}': pricing {field} must be a finite non-negative number"
                );
            }
        }
    }
    Ok(())
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("name", &self.name)
            .field("api", &self.api.to_string())
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| "<redacted>".to_owned()),
            )
            .field("api_key_env", &self.api_key_env)
            .field("models", &self.models)
            .field("headers", &self.headers)
            .field("settings", &self.settings)
            .finish()
    }
}

impl Provider {
    /// Label to show for this provider: the display name when it carries one,
    /// otherwise the configuration key.
    pub fn display<'a>(&'a self, key: &'a str) -> &'a str {
        match self.name.as_deref() {
            Some(name) if !name.trim().is_empty() => name,
            _ => key,
        }
    }
}

/// Deterministic provider identifier derived from a display name: lowercased,
/// every run of characters outside `[a-z0-9]` folded into a single `-`, leading
/// and trailing `-` trimmed. Non-ASCII characters are treated as separators; a
/// slug that ends up empty is the literal `provider`.
pub fn slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut separator = false;
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            separator = false;
            slug.push(character.to_ascii_lowercase());
        } else {
            separator = true;
        }
    }
    if slug.is_empty() {
        "provider".to_owned()
    } else {
        slug
    }
}

/// Rejects anything that is not an absolute HTTP(S) URL without query or
/// fragment: those parts cannot be preserved when request paths are appended.
pub fn validate_base_url(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).ok();
    ensure!(
        parsed.is_some_and(|parsed| matches!(parsed.scheme(), "http" | "https")
            && parsed.query().is_none()
            && parsed.fragment().is_none()),
        "Invalid base_url: {url}"
    );
    Ok(())
}

impl Config {
    /// Rejects configurations that must never reach the network or the disk.
    /// The errors are short English sentences because the wizard shows them
    /// verbatim in its status line. Validation itself never writes to disk.
    #[allow(dead_code, reason = "validates a config before the wizard writes it")]
    pub fn validate(&self) -> Result<()> {
        for (key, provider) in &self.providers {
            ensure!(
                valid_provider_key(key),
                "provider '{key}' key must be a lowercase slug: letters, digits and dashes without a leading or trailing dash"
            );
            // Include the provider key so users can locate the invalid URL.
            if validate_base_url(&provider.base_url).is_err() {
                bail!(
                    "provider '{key}' base_url '{}' must be an absolute http(s) URL without query or fragment",
                    provider.base_url
                );
            }
            ensure!(
                !(provider.api_key.is_some() && provider.api_key_env.is_some()),
                "provider '{key}' must set either api_key or api_key_env, not both"
            );
            if let Some(name) = provider.api_key_env.as_deref() {
                ensure!(
                    valid_env_name(name),
                    "provider '{key}' api_key_env '{name}' is not a valid environment variable name"
                );
            }
            let mut ids: BTreeSet<&str> = BTreeSet::new();
            for model in &provider.models {
                ensure!(
                    !model.trim().is_empty(),
                    "provider '{key}' has an empty model id"
                );
                ensure!(
                    !model.chars().any(char::is_whitespace),
                    "provider '{key}' model id '{model}' must not contain whitespace"
                );
                ensure!(
                    ids.insert(model.as_str()),
                    "provider '{key}' lists model '{model}' more than once"
                );
            }
            for model in provider.settings.keys() {
                ensure!(
                    ids.contains(model.as_str()),
                    "provider '{key}' has settings for the unregistered model '{model}'"
                );
            }
            for (model, settings) in &provider.settings {
                validate_settings(key, model, settings)?;
            }
        }
        // An empty `default_model` is valid in every situation: the app then
        // opens in local mode and the user can configure a model through the
        // wizard at any time. A non-empty value must resolve, so a typo never
        // silently degrades the session to local mode.
        if !self.default_model.trim().is_empty() && self.select(None).is_err() {
            bail!(
                "default_model '{}' must name a registered provider and model",
                self.default_model
            );
        }
        Ok(())
    }

    /// Settings recorded for `model`, when the user configured any.
    #[allow(dead_code, reason = "reads the model detail rows")]
    pub fn model_settings(&self, provider: &str, model: &str) -> Option<&ModelSettings> {
        self.providers.get(provider)?.settings.get(model)
    }

    /// Settings recorded for `model`, inserting an empty entry when there is
    /// none. An unknown provider has no slot to insert into, so the returned
    /// settings live in the module private scratch slot and are not stored:
    /// callers can edit them without the risk of a panic, and the write is
    /// dropped on the floor.
    #[allow(dead_code, reason = "edits the model detail rows")]
    pub fn model_settings_mut(&mut self, provider: &str, model: &str) -> &mut ModelSettings {
        if !self.providers.contains_key(provider) {
            return &mut self.scratch;
        }
        self.providers
            .get_mut(provider)
            .expect("presence checked above")
            .settings
            .entry(model.to_owned())
            .or_default()
    }

    /// Label to show for a model: the display name when it carries one,
    /// otherwise the id itself.
    #[allow(dead_code, reason = "labels the model lists")]
    pub fn model_label(&self, provider: &str, model: &str) -> String {
        match self.model_settings(provider, model) {
            Some(settings) => match settings.display_name.as_deref() {
                Some(name) if !name.trim().is_empty() => name.to_owned(),
                _ => model.to_owned(),
            },
            None => model.to_owned(),
        }
    }

    /// Points `default_model` at `provider/model`.
    #[allow(dead_code, reason = "backs the `Set as default` action")]
    pub fn set_default_model(&mut self, provider: &str, model: &str) {
        self.default_model = format!("{provider}/{model}");
    }

    /// Removes a model id and its settings entry, then repairs `default_model`
    /// with the same rule the wizard uses after deleting a provider.
    #[allow(dead_code, reason = "backs the `Delete model` action")]
    pub fn remove_model(&mut self, provider: &str, model: &str) {
        if let Some(entry) = self.providers.get_mut(provider) {
            entry.models.retain(|id| id != model);
            entry.settings.remove(model);
        }
        self.repair_default_model();
    }

    /// Keeps `default_model` when it still resolves, otherwise moves it to the
    /// first remaining model and clears it when nothing valid is left. Shared
    /// rule: the wizard's provider-delete path applies exactly this order.
    #[allow(dead_code, reason = "shared rule behind the delete paths")]
    pub fn repair_default_model(&mut self) {
        if self.select(None).is_ok() {
            return;
        }
        self.default_model = self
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

    pub fn load(path: &Path) -> Result<Option<Self>> {
        let contents = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Some(toml::from_str(&contents)?))
    }

    /// Writes the configuration atomically: the TOML text is serialized into a
    /// temporary file in the same directory as `path`, then renamed over it. The
    /// file is created with mode `0o600` on unix.
    pub fn save(&self, path: &Path) -> Result<()> {
        Self::save_text(path, &toml::to_string(self)?)
    }

    fn save_text(path: &Path, text: &str) -> Result<()> {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        fs::create_dir_all(parent).with_context(|| parent.display().to_string())?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.toml".to_owned());
        // `rename` is only atomic within one filesystem, hence the temp file lives
        // next to the destination.
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let temporary = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        write_atomic(&temporary, path, text).with_context(|| path.display().to_string())?;
        Ok(())
    }

    /// Path of the configuration file:
    /// `$XDG_CONFIG_HOME/nexi-agent/config.toml`, defaulting to
    /// `~/.config/nexi-agent/config.toml`.
    ///
    /// A legacy `~/.local/nexi-agent/config.toml` is migrated once; when the
    /// migration is impossible the legacy file is read in place. This is the
    /// only startup step that may touch the file system next to the config, and
    /// it never changes its content.
    pub fn path() -> Result<PathBuf> {
        Self::load_default().map(|(_, path)| path)
    }

    /// Startup entry point: [`Config::load_at`] with the process environment.
    pub fn load_default() -> Result<(Option<Self>, PathBuf)> {
        let home = std::env::home_dir().context("Could not determine the home directory")?;
        let xdg = std::env::var_os("XDG_CONFIG_HOME");
        Self::load_at(xdg.as_deref(), &home)
    }

    /// Load the configuration and report the path it resolved to.
    ///
    /// `xdg_config_home` and `home` are injected so the resolution — including
    /// the one-time legacy migration — is testable without touching the process
    /// environment or the real home directory. Loading never creates anything.
    pub fn load_at(
        xdg_config_home: Option<&std::ffi::OsStr>,
        home: &Path,
    ) -> Result<(Option<Self>, PathBuf)> {
        let preferred = resolve_config_path(xdg_config_home, home);
        let path = adopt_config(preferred, legacy_config_path(home));
        let loaded = Self::load(&path).with_context(|| path.display().to_string())?;
        Ok((loaded, path))
    }

    pub fn select<'a>(&'a self, name: Option<&'a str>) -> Result<(&'a Provider, &'a str)> {
        let name = name.unwrap_or(&self.default_model);
        let (provider, model) = name
            .split_once('/')
            .context("Use the provider/model format")?;
        let settings = self
            .providers
            .get(provider)
            .with_context(|| format!("Unknown provider: {provider}"))?;
        ensure!(
            !model.is_empty() && settings.models.iter().any(|id| id == model),
            "Unregistered model: {name}"
        );
        Ok((settings, model))
    }

    /// Lowercase slug of `display`, suffixed with the lowest free `-2`, `-3`, …
    /// when the plain slug is already taken.
    pub fn unique_id(&self, display: &str) -> String {
        let base = slug(display);
        if !self.providers.contains_key(&base) {
            return base;
        }
        let mut suffix = 2;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !self.providers.contains_key(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }
}

/// Directory of the configuration inside the XDG config base.
const CONFIG_DIR: &str = "nexi-agent";

/// File name of the configuration inside [`CONFIG_DIR`].
const CONFIG_FILE: &str = "config.toml";

/// Pure resolution of the configuration path:
/// `<base>/nexi-agent/config.toml`.
///
/// `xdg_config_home` is honoured only when it is non-empty and absolute — the
/// XDG specification requires a relative value to be ignored — otherwise the
/// base is `home/.config`. Trailing slashes and empty components are handled by
/// [`PathBuf::join`].
pub fn resolve_config_path(xdg_config_home: Option<&std::ffi::OsStr>, home: &Path) -> PathBuf {
    let base = match xdg_config_home {
        Some(value) if !value.is_empty() && Path::new(value).is_absolute() => PathBuf::from(value),
        _ => home.join(".config"),
    };
    base.join(CONFIG_DIR).join(CONFIG_FILE)
}

/// Pre-XDG location of the file, read (and migrated once) for back-compat.
fn legacy_config_path(home: &Path) -> PathBuf {
    home.join(".local").join(CONFIG_DIR).join(CONFIG_FILE)
}

/// Choose the file to read and migrate a legacy one exactly once.
///
/// - the XDG file exists: it wins and the legacy file is left untouched;
/// - only the legacy file exists: move it, falling back to reading it in place
///   when the move fails (read-only directory, permissions, cross-device);
/// - neither exists: the XDG path, created on the first save.
pub(crate) fn adopt_config(preferred: PathBuf, legacy: PathBuf) -> PathBuf {
    if preferred.exists() || !legacy.exists() {
        return preferred;
    }
    match migrate_config(&legacy, &preferred) {
        Ok(()) => preferred,
        Err(_) => legacy,
    }
}

/// Move `legacy` to `preferred` without ever losing it.
///
/// The caller guarantees `preferred` does not exist, so nothing is overwritten.
/// A same-filesystem rename is atomic; otherwise a private copy is published
/// atomically, flushed to disk and only then is the source removed.
fn migrate_config(legacy: &Path, preferred: &Path) -> io::Result<()> {
    let Some(parent) = preferred.parent() else {
        return Err(io::Error::other("configuration path has no directory"));
    };
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A directory the owner made read-only is respected even when the
        // process happens to run as root, where `rename` would silently succeed.
        let mode = fs::metadata(parent)?.permissions().mode();
        if mode & 0o200 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not writable", parent.display()),
            ));
        }
        // The directory holds credentials; keep it private.
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    if fs::rename(legacy, preferred).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A hand-written legacy file may be group readable; pin 0600.
            let _ = fs::set_permissions(preferred, fs::Permissions::from_mode(0o600));
        }
        return Ok(());
    }
    // Different filesystem: publish a private copy atomically, flush it, then
    // drop the source so a crash can never leave the only copy half written.
    let text = fs::read_to_string(legacy)?;
    let temporary = parent.join(format!(".{CONFIG_FILE}.{}.migrate.tmp", std::process::id()));
    write_atomic(&temporary, preferred, &text)?;
    if let Ok(file) = fs::File::open(preferred) {
        let _ = file.sync_all();
    }
    fs::remove_file(legacy)
}

fn create_private(temp: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(temp)
}

fn write_atomic(temp: &Path, path: &Path, text: &str) -> io::Result<()> {
    let result = write_temp(temp, path, text);
    if result.is_err() {
        // Never leave a partial configuration behind.
        let _ = fs::remove_file(temp);
    }
    result
}

fn write_temp(temp: &Path, path: &Path, text: &str) -> io::Result<()> {
    use io::Write;
    let mut file = create_private(temp)?;
    file.write_all(text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `mode` above is filtered through the umask; pin the exact bits.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.flush()?;
    drop(file);
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    fn full_provider() -> Provider {
        Provider {
            name: Some("OpenRouter".into()),
            api: Api::ChatCompletions,
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: Some("sk-test-123".into()),
            api_key_env: Some("OPENROUTER_API_KEY".into()),
            models: vec!["openai/gpt-4.1".into()],
            headers: BTreeMap::from([(
                "HTTP-Referer".to_string(),
                "https://example.com".to_string(),
            )]),
            settings: BTreeMap::from([(
                "openai/gpt-4.1".to_string(),
                ModelSettings {
                    reasoning_effort: Some("medium".into()),
                    context_window: NonZeroU64::new(200_000),
                    ..ModelSettings::default()
                },
            )]),
        }
    }

    fn full_config() -> Config {
        Config {
            default_model: "openrouter/openai/gpt-4.1".into(),
            providers: BTreeMap::from([("openrouter".to_string(), full_provider())]),
            ..Config::default()
        }
    }

    fn bare_provider() -> Provider {
        Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: BTreeMap::new(),
            settings: BTreeMap::new(),
        }
    }

    fn toml_text(config: &Config) -> String {
        toml::to_string(config).unwrap()
    }

    #[test]
    fn selects_default_and_override() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        let (provider, model) = config.select(None).unwrap();
        assert!(matches!(provider.api, Api::Responses));
        assert_eq!(model, "gpt-4.1-mini");
        let (provider, model) = config.select(Some("openai-chat/gpt-4.1")).unwrap();
        assert!(matches!(provider.api, Api::ChatCompletions));
        assert_eq!(model, "gpt-4.1");
        assert!(config.select(Some("openai/unknown")).is_err());
        assert!(config.select(Some("unknown/model")).is_err());
    }

    // C01
    #[test]
    fn example_config_loads_with_defaults_for_additive_fields() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert_eq!(config.default_model, "openai/gpt-4.1-mini");
        assert_eq!(
            config.providers.keys().cloned().collect::<Vec<String>>(),
            vec!["openai".to_string(), "openai-chat".to_string()]
        );
        for provider in config.providers.values() {
            assert_eq!(provider.name, None);
            assert_eq!(provider.api_key, None);
            assert!(provider.headers.is_empty());
            assert_eq!(provider.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        }
        let openai = &config.providers["openai"];
        assert!(matches!(openai.api, Api::Responses));
        assert!(matches!(
            config.providers["openai-chat"].api,
            Api::ChatCompletions
        ));
        let settings = &openai.settings["gpt-4.1-mini"];
        assert_eq!(settings.context_window, NonZeroU64::new(1_047_576));
        assert_eq!(settings.reasoning_effort, None);
        assert_eq!(openai.models, vec!["gpt-4.1-mini", "gpt-4.1"]);
        assert!(toml::from_str::<Config>(include_str!("../config.example.toml")).is_ok());
    }

    // C02
    #[test]
    fn select_keeps_legacy_behaviour_and_error_text() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        let (provider, model) = config.select(None).unwrap();
        assert!(matches!(provider.api, Api::Responses));
        assert_eq!(model, "gpt-4.1-mini");
        let (provider, model) = config.select(Some("openai-chat/gpt-4.1")).unwrap();
        assert!(matches!(provider.api, Api::ChatCompletions));
        assert_eq!(model, "gpt-4.1");
        assert_eq!(
            config.select(Some("nope")).unwrap_err().to_string(),
            "Use the provider/model format"
        );
        assert_eq!(
            config
                .select(Some("unknown/model"))
                .unwrap_err()
                .to_string(),
            "Unknown provider: unknown"
        );
        assert_eq!(
            config
                .select(Some("openai/unknown"))
                .unwrap_err()
                .to_string(),
            "Unregistered model: openai/unknown"
        );
        assert!(config.select(Some("openai/")).is_err());
    }

    // C03
    #[test]
    fn full_provider_round_trips_through_toml() {
        let config = full_config();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), Some(config.clone()));
        assert_eq!(
            toml::from_str::<Config>(&toml_text(&config)).unwrap(),
            config
        );
        let (provider, model) = config.select(None).unwrap();
        assert_eq!(model, "openai/gpt-4.1");
        assert_eq!(provider.name.as_deref(), Some("OpenRouter"));
    }

    // C04
    #[test]
    fn serialized_provider_contains_expected_toml_fragments() {
        let text = toml_text(&full_config());
        assert!(text.contains("name = \"OpenRouter\""), "{text}");
        assert!(text.contains("api = \"chat-completions\""), "{text}");
        assert!(
            text.contains("base_url = \"https://openrouter.ai/api/v1\""),
            "{text}"
        );
        assert!(text.contains("api_key = \"sk-test-123\""), "{text}");
        assert!(
            text.contains("api_key_env = \"OPENROUTER_API_KEY\""),
            "{text}"
        );
        assert!(text.contains("models = [\"openai/gpt-4.1\"]"), "{text}");
        assert!(text.contains("[providers.openrouter.headers]"), "{text}");
        assert!(text.contains("HTTP-Referer"), "{text}");
        assert!(text.contains("= \"https://example.com\""), "{text}");
        assert!(
            text.contains("[providers.openrouter.settings.\"openai/gpt-4.1\"]"),
            "{text}"
        );
        assert!(text.contains("context_window = 200000"), "{text}");
        assert!(text.contains("reasoning_effort = \"medium\""), "{text}");
        assert!(!text.contains("Some("), "{text}");
    }

    // C05
    #[test]
    fn empty_optional_fields_are_omitted() {
        let mut provider = bare_provider();
        provider.base_url = "https://api.openai.com/v1".into();
        provider.api_key_env = Some("OPENAI_API_KEY".into());
        let config = Config {
            default_model: "p/test".into(),
            providers: BTreeMap::from([("p".to_string(), provider)]),
            ..Config::default()
        };
        let text = toml_text(&config);
        assert!(!text.contains("api_key ="), "{text}");
        assert!(!text.contains("headers"), "{text}");
        assert!(!text.contains("settings"), "{text}");
        assert!(!text.contains("name ="), "{text}");
        assert!(text.contains("api_key_env = \"OPENAI_API_KEY\""), "{text}");
        assert!(text.contains("models = [\"test\"]"), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    // C06
    #[test]
    fn provider_debug_redacts_inline_api_key() {
        let provider = full_provider();
        let debug = format!("{provider:?}");
        let config_debug = format!("{:?}", full_config());
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("sk-test-123"), "{debug}");
        assert!(!config_debug.contains("sk-test-123"), "{config_debug}");
        assert!(debug.contains("OpenRouter"), "{debug}");
        assert!(debug.contains("chat-completions"), "{debug}");
    }

    // C07
    #[test]
    fn default_config_round_trips() {
        let config = Config::default();
        assert!(config.default_model.is_empty());
        assert!(config.providers.is_empty());
        assert_eq!(
            toml::from_str::<Config>(&toml_text(&config)).unwrap(),
            config
        );
        assert_eq!(toml::from_str::<Config>("").unwrap(), config);
        assert_eq!(
            toml::from_str::<Config>("default_model = \"\"\n").unwrap(),
            config
        );
        assert_eq!(config.clone(), config);
        assert!(!format!("{config:?}").is_empty());
    }

    // C08
    #[test]
    fn save_then_load_round_trip_has_private_mode_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = full_config();
        config.save(&path).unwrap();
        assert!(path.is_file());
        assert_eq!(Config::load(&path).unwrap(), Some(config));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("api_key = \"sk-test-123\""), "{raw}");
    }

    // C09
    #[test]
    fn picker_updates_only_its_key_and_preserves_provider_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = r#"default_model = "demo/a" # active
[providers.demo]
api = "chat-completions"
base_url = "https://example.org"
models = ["a", "lab/b"]
[providers.demo.settings."lab/b".thinking]
default_effort = "low"
[providers.demo.settings."lab/b".thinking.mapping]
high = 8192 # custom budget
"#;
        fs::write(&path, original).unwrap();
        let mut first = Config::load(&path).unwrap().unwrap();
        let mut second = first.clone();
        first.default_model = "demo/lab/b".into();
        first.save_choice(&path, None).unwrap();
        second
            .effort_overrides
            .insert("demo/lab/b".into(), Effort::High);
        second.save_choice(&path, Some("demo/lab/b")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&original.replace("demo/a", "demo/lab/b")));
        let mut saved = Config::load(&path).unwrap().unwrap();
        let level = |c: &Config| {
            c.model_settings("demo", "lab/b")
                .unwrap()
                .thinking
                .as_ref()
                .unwrap()
                .default_effort
        };
        assert_eq!(level(&saved), Some(Effort::Low));
        assert_eq!(level(&saved.with_efforts()), Some(Effort::High));
        saved
            .model_settings_mut("demo", "lab/b")
            .thinking
            .as_mut()
            .unwrap()
            .mapping
            .insert(Effort::High, EffortValue::Unsupported);
        assert_eq!(level(&saved.with_efforts()), Some(Effort::Low));
        saved.effort_overrides.clear();
        saved.save_choice(&path, Some("demo/lab/b")).unwrap();
        let reloaded = Config::load(&path).unwrap().unwrap();
        assert!(reloaded.effort_overrides.is_empty());
        assert_eq!(level(&reloaded.with_efforts()), Some(Effort::Low));
    }

    #[test]
    fn picker_refuses_to_overwrite_a_broken_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[unfinished").unwrap();
        assert!(Config::default().save_choice(&path, None).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "[unfinished");
    }

    #[test]
    fn save_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/config.toml");
        let config = full_config();
        config.save(&path).unwrap();
        assert!(dir.path().join("nested/deeper").is_dir());
        assert_eq!(Config::load(&path).unwrap(), Some(config));
    }

    // C10
    #[test]
    fn save_leaves_no_temp_file_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut first = bare_provider();
        first.models = vec!["x".into()];
        let config = Config {
            default_model: "a/x".into(),
            providers: BTreeMap::from([("a".to_string(), first)]),
            ..Config::default()
        };
        config.save(&path).unwrap();
        let entries = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 1);
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name(),
            "config.toml"
        );

        let mut second = bare_provider();
        second.models = vec!["y".into()];
        let config = Config {
            default_model: "b/y".into(),
            providers: BTreeMap::from([("b".to_string(), second)]),
            ..Config::default()
        };
        config.save(&path).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(Config::load(&path).unwrap().unwrap().default_model, "b/y");
        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw.matches("default_model").count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    // C11
    #[test]
    fn slug_rules_are_deterministic() {
        assert_eq!(slug("OpenRouter"), "openrouter");
        assert_eq!(slug("My Cool  API!"), "my-cool-api");
        assert_eq!(slug("--x--"), "x");
        assert_eq!(slug("Open Router 2"), "open-router-2");
        assert_eq!(slug("openai-chat"), "openai-chat");
        assert_eq!(slug("  Mixed CASE  "), "mixed-case");
        assert_eq!(slug("a"), "a");
        assert_eq!(slug("A_B.c"), "a-b-c");
        assert_eq!(slug(&slug("My Cool  API!")), "my-cool-api");
    }

    // C12
    #[test]
    fn slug_non_ascii_uses_documented_fallback() {
        assert_eq!(slug("Küche"), "k-che");
        assert_eq!(slug("日本語"), "provider");
        assert_eq!(slug(""), "provider");
        assert_eq!(slug("---"), "provider");
        assert_eq!(slug("É"), "provider");
    }

    // C13
    #[test]
    fn unique_id_suffixes_collisions_in_ascending_order() {
        let empty = Config::default();
        assert_eq!(empty.unique_id("OpenRouter"), "openrouter");

        let one = Config {
            providers: BTreeMap::from([("openrouter".to_string(), full_provider())]),
            ..Config::default()
        };
        assert_eq!(one.unique_id("OpenRouter"), "openrouter-2");

        let two = Config {
            providers: BTreeMap::from([
                ("openrouter".to_string(), full_provider()),
                ("openrouter-2".to_string(), full_provider()),
            ]),
            ..Config::default()
        };
        assert_eq!(two.unique_id("OpenRouter"), "openrouter-3");
        assert_eq!(two.unique_id("OpenRouter 2"), "openrouter-2-2");

        let gap = Config {
            providers: BTreeMap::from([
                ("openrouter".to_string(), full_provider()),
                ("openrouter-3".to_string(), full_provider()),
            ]),
            ..Config::default()
        };
        assert_eq!(gap.unique_id("OpenRouter"), "openrouter-2");

        for config in [&empty, &one, &two, &gap] {
            assert_eq!(config.unique_id("New Thing"), "new-thing");
        }
    }

    // C14
    #[test]
    fn provider_id_is_stable_across_renaming() {
        let mut config = full_config();
        config.providers.get_mut("openrouter").unwrap().name = Some("My Router".into());
        assert_eq!(
            toml::from_str::<Config>(&toml_text(&config)).unwrap(),
            config
        );
        assert_eq!(
            config.providers.keys().cloned().collect::<Vec<String>>(),
            vec!["openrouter".to_string()]
        );
        assert_eq!(
            config.providers["openrouter"].display("openrouter"),
            "My Router"
        );
        let text = toml_text(&config);
        assert!(text.contains("name = \"My Router\""), "{text}");
        assert!(!text.contains("[providers.my-router]"), "{text}");
        assert_eq!(config.unique_id("My Router"), "my-router");
        assert!(config.providers.contains_key("openrouter"));
    }

    // C15
    #[test]
    fn provider_display_prefers_name_then_key() {
        assert_eq!(full_provider().display("openrouter"), "OpenRouter");
        let mut provider = full_provider();
        provider.name = None;
        assert_eq!(provider.display("openrouter"), "openrouter");
        let mut provider = full_provider();
        provider.name = Some(String::new());
        assert_eq!(provider.display("openrouter"), "openrouter");
        let key = String::from("openrouter");
        assert_eq!(full_provider().display(&key), "OpenRouter");
    }

    // C24
    #[test]
    fn config_rejects_unknown_keys_but_accepts_old_toml() {
        let error = toml::from_str::<Config>("default_model = \"\"\nunknown = 1\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown"), "{error}");
        assert!(error.contains("unknown field"), "{error}");

        let error = toml::from_str::<Config>(
            "default_model = \"openai/m\"\n[providers.openai]\napi = \"responses\"\n\
             base_url = \"https://x/v1\"\nmodels = [\"m\"]\nfoo = 1\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("foo"), "{error}");

        let error = toml::from_str::<Config>(
            "default_model = \"openai/m\"\n[providers.openai]\napi = \"responses\"\n\
             base_url = \"https://x/v1\"\nmodels = [\"m\"]\n\
             [providers.openai.settings.\"m\"]\ncontext_window = 1\nbar = 2\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("bar"), "{error}");

        let legacy: Config = toml::from_str(
            "default_model = \"openai/gpt-4.1-mini\"\n\n[providers.openai]\n\
             api = \"responses\"\nbase_url = \"https://api.openai.com/v1\"\n\
             api_key_env = \"OPENAI_API_KEY\"\nmodels = [\"gpt-4.1-mini\"]\n",
        )
        .unwrap();
        let provider = &legacy.providers["openai"];
        assert_eq!(provider.name, None);
        assert_eq!(provider.api_key, None);
        assert!(provider.headers.is_empty());
        assert!(provider.settings.is_empty());

        let missing_models = toml::from_str::<Config>(
            "default_model = \"openai/m\"\n[providers.openai]\napi = \"responses\"\n\
             base_url = \"https://x/v1\"\n",
        );
        assert!(missing_models.is_err());

        let wrong_case = toml::from_str::<Config>(
            "default_model = \"openai/m\"\n[providers.openai]\napi = \"Chat-Completions\"\n\
             base_url = \"https://x/v1\"\nmodels = [\"m\"]\n",
        );
        assert!(wrong_case.is_err());
    }

    // C25
    #[test]
    fn base_url_validation_rejects_non_http_schemes() {
        for accepted in [
            "http://localhost:8080/v1",
            "https://openrouter.ai/api/v1",
            "https://x",
            "http://127.0.0.1:1/v1/",
        ] {
            assert!(validate_base_url(accepted).is_ok(), "{accepted}");
        }
        for rejected in [
            "ftp://example.com",
            "file:///etc/passwd",
            "not a url",
            "",
            "https://openrouter.ai/api/v1?x=1",
            "https://openrouter.ai/api/v1#frag",
            "ws://example.com",
        ] {
            let error = validate_base_url(rejected).unwrap_err().to_string();
            assert!(error.contains("Invalid base_url"), "{rejected}: {error}");
        }
    }

    // -------------------------------------------------------------------------
    // B1 — model configuration schema
    // -------------------------------------------------------------------------

    /// Settings that use every new field: scalars, enums, vectors and all four
    /// sub-tables. A round trip through TOML proves the whole schema.
    fn full_settings() -> ModelSettings {
        ModelSettings {
            display_name: Some("GPT-4.1 mini".into()),
            description: Some("Small, fast and cheap".into()),
            enabled: Some(false),
            api: Some(Api::ChatCompletions),
            max_input_tokens: NonZeroU64::new(900_000),
            max_output_tokens: NonZeroU64::new(32_000),
            default_output_tokens: NonZeroU64::new(4_096),
            context_window: NonZeroU64::new(1_000_000),
            reasoning_effort: Some("medium".into()),
            input_modalities: Some(vec![Modality::Text, Modality::Image, Modality::File]),
            output_modalities: Some(vec![Modality::Text]),
            thinking: Some(Thinking {
                support: Some(Tristate::Enabled),
                default_effort: Some(Effort::High),
                efforts: Some(vec![
                    Effort::Low,
                    Effort::Medium,
                    Effort::High,
                    Effort::XHigh,
                    Effort::Max,
                ]),
                format: Some(RequestFormat::Custom("thinking.budget_tokens".into())),
                budget: Some(Budget::Fixed(NonZeroU64::new(8_192).unwrap())),
                mapping: BTreeMap::from([
                    (Effort::Low, EffortValue::String("low".into())),
                    (Effort::Medium, EffortValue::Tokens(4_096)),
                    (Effort::High, EffortValue::Unsupported),
                    (Effort::XHigh, EffortValue::Omit),
                    (Effort::Max, EffortValue::Bool(true)),
                ]),
            }),
            capabilities: Some(Capabilities {
                tool_calling: Some(Tristate::Enabled),
                parallel_tool_calls: Some(Tristate::Auto),
                streaming: Some(Tristate::Disabled),
                structured_output: Some(Tristate::Enabled),
                system_message: Some(Tristate::Auto),
                prompt_caching: Some(Tristate::Enabled),
            }),
            pricing: Some(Pricing {
                input_per_million: Some(0.4),
                output_per_million: Some(1.6),
                cache_read_per_million: Some(0.1),
                cache_write_per_million: None,
            }),
            advanced: Some(Advanced {
                temperature: Some(0.3),
                top_p: Some(0.95),
                max_retries: Some(2),
                request_timeout_secs: Some(300),
                headers: BTreeMap::from([
                    ("X-Tier".into(), "pro".into()),
                    ("X-Thinking".into(), "on".into()),
                ]),
                extra_params: BTreeMap::from([
                    ("verbosity".into(), toml::Value::String("low".into())),
                    ("seed".into(), toml::Value::Integer(7)),
                ]),
                compatibility: Some(Compatibility {
                    max_tokens_field: Some(Tristate::Enabled),
                    json_mode: Some(Tristate::Auto),
                    omit_empty_system: Some(Tristate::Disabled),
                }),
            }),
        }
    }

    fn settings_config() -> Config {
        let mut provider = bare_provider();
        provider.models = vec!["test".into()];
        provider.settings = BTreeMap::from([("test".to_owned(), full_settings())]);
        Config {
            default_model: "p/test".to_owned(),
            providers: BTreeMap::from([("p".to_owned(), provider)]),
            ..Config::default()
        }
    }

    fn valid_config() -> Config {
        let config = Config {
            default_model: "p/test".to_owned(),
            providers: BTreeMap::from([("p".to_owned(), bare_provider())]),
            ..Config::default()
        };
        config.validate().expect("fixture must validate");
        config
    }

    fn validation_error(config: &Config) -> String {
        config
            .validate()
            .expect_err("validation must reject this configuration")
            .to_string()
    }

    fn settings_config_with(settings: ModelSettings) -> Config {
        let mut provider = bare_provider();
        provider.settings = BTreeMap::from([("test".to_owned(), settings)]);
        Config {
            default_model: "p/test".to_owned(),
            providers: BTreeMap::from([("p".to_owned(), provider)]),
            ..Config::default()
        }
    }

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Wrapped<T> {
        value: T,
    }

    fn toml_round_trip<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
        value: T,
    ) -> String {
        let text = toml::to_string(&Wrapped { value }).unwrap();
        let parsed: Wrapped<T> = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed.value,
            toml::from_str::<Wrapped<T>>(&text).unwrap().value
        );
        text
    }

    // B1-01
    #[test]
    fn model_settings_with_every_new_field_round_trips_through_toml() {
        let config = settings_config();
        let text = toml_text(&config);
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), Some(config.clone()));

        for fragment in [
            "display_name = \"GPT-4.1 mini\"",
            "description = \"Small, fast and cheap\"",
            "enabled = false",
            "api = \"chat-completions\"",
            "max_input_tokens = 900000",
            "max_output_tokens = 32000",
            "default_output_tokens = 4096",
            "context_window = 1000000",
            "reasoning_effort = \"medium\"",
            "input_modalities = [\"text\", \"image\", \"file\"]",
            "output_modalities = [\"text\"]",
            "[providers.p.settings.test.thinking]",
            "support = \"enabled\"",
            "default_effort = \"high\"",
            "efforts = [\"low\", \"medium\", \"high\", \"xhigh\", \"max\"]",
            "format = \"custom:thinking.budget_tokens\"",
            "budget = 8192",
            "[providers.p.settings.test.thinking.mapping]",
            "low = \"low\"",
            "medium = 4096",
            "high = \"unsupported\"",
            "xhigh = \"omit\"",
            "max = true",
            "[providers.p.settings.test.capabilities]",
            "tool_calling = \"enabled\"",
            "parallel_tool_calls = \"auto\"",
            "streaming = \"disabled\"",
            "structured_output = \"enabled\"",
            "system_message = \"auto\"",
            "prompt_caching = \"enabled\"",
            "[providers.p.settings.test.pricing]",
            "input_per_million = 0.4",
            "output_per_million = 1.6",
            "cache_read_per_million = 0.1",
            "[providers.p.settings.test.advanced]",
            "temperature = 0.3",
            "top_p = 0.95",
            "max_retries = 2",
            "request_timeout_secs = 300",
            "[providers.p.settings.test.advanced.headers]",
            "X-Tier = \"pro\"",
            "X-Thinking = \"on\"",
            "[providers.p.settings.test.advanced.extra_params]",
            "verbosity = \"low\"",
            "seed = 7",
            "[providers.p.settings.test.advanced.compatibility]",
            "max_tokens_field = \"enabled\"",
            "json_mode = \"auto\"",
            "omit_empty_system = \"disabled\"",
        ] {
            assert!(text.contains(fragment), "missing {fragment:?} in\n{text}");
        }
        // A model without any of the new fields serializes exactly as before,
        // which is what keeps old files byte stable.
        let legacy = settings_config_with(ModelSettings {
            context_window: NonZeroU64::new(1_000),
            reasoning_effort: Some("low".into()),
            ..ModelSettings::default()
        });
        let legacy_text = toml_text(&legacy);
        let table = legacy_text
            .split("[providers.p.settings.test]")
            .nth(1)
            .expect("settings table");
        assert_eq!(
            table.trim(),
            "context_window = 1000\nreasoning_effort = \"low\"",
            "{legacy_text}"
        );
    }

    // B1-02
    #[test]
    fn effort_and_tristate_use_the_documented_spellings() {
        for (effort, spelling) in [
            (Effort::Off, "off"),
            (Effort::Minimal, "minimal"),
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::XHigh, "xhigh"),
            (Effort::Max, "max"),
        ] {
            assert_eq!(
                serde_json::to_string(&effort).unwrap(),
                format!("\"{spelling}\"")
            );
            assert_eq!(Effort::parse(spelling), Some(effort));
            assert_eq!(effort.as_str(), spelling);
            toml_round_trip(effort);
        }
        assert!(Effort::parse("XXHIGH").is_none());
        assert_eq!(Effort::Off.ordinal(), 0);
        assert_eq!(Effort::Max.ordinal(), 6);
        for (index, effort) in Effort::ALL.into_iter().enumerate() {
            assert_eq!(usize::from(effort.ordinal()), index);
        }
        let labels: BTreeSet<&str> = Effort::ALL.iter().map(|e| e.label()).collect();
        assert_eq!(labels.len(), Effort::ALL.len());

        for (state, spelling, resolved) in [
            (Tristate::Auto, "auto", true),
            (Tristate::Enabled, "enabled", true),
            (Tristate::Disabled, "disabled", false),
        ] {
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{spelling}\"")
            );
            assert!(toml_round_trip(state).contains(spelling));
            assert_eq!(state.resolve(), resolved);
        }
        for (modality, spelling) in [
            (Modality::Text, "text"),
            (Modality::Image, "image"),
            (Modality::Audio, "audio"),
            (Modality::Video, "video"),
            (Modality::File, "file"),
        ] {
            assert_eq!(
                serde_json::to_string(&modality).unwrap(),
                format!("\"{spelling}\"")
            );
            assert!(toml_round_trip(modality).contains(spelling));
        }
    }

    // B1-03
    #[test]
    fn effort_value_serializes_omit_unsupported_tokens_and_booleans() {
        for (value, fragment, label) in [
            (
                EffortValue::String("high".into()),
                "value = \"high\"",
                "high",
            ),
            (EffortValue::Tokens(4096), "value = 4096", "4096"),
            (EffortValue::Bool(true), "value = true", "true"),
            (EffortValue::Bool(false), "value = false", "false"),
            (EffortValue::Omit, "value = \"omit\"", "Omit"),
            (
                EffortValue::Unsupported,
                "value = \"unsupported\"",
                "Unsupported",
            ),
        ] {
            let text = toml_round_trip(value.clone());
            assert!(text.contains(fragment), "{value:?}: {text}");
            assert_eq!(value.label(), label);
        }
        // Strings that collide with the two sentinels cannot be expressed: the
        // TOML spelling always deserializes to `Omit` / `Unsupported`.
        let parsed: Wrapped<EffortValue> = toml::from_str("value = \"omit\"").unwrap();
        assert_eq!(parsed.value, EffortValue::Omit);
        let parsed: Wrapped<EffortValue> = toml::from_str("value = \"unsupported\"").unwrap();
        assert_eq!(parsed.value, EffortValue::Unsupported);
        assert!(toml::from_str::<Wrapped<EffortValue>>("value = -1").is_err());
        assert!(toml::from_str::<Wrapped<EffortValue>>("value = 1.5").is_err());
    }

    // B1-04
    #[test]
    fn budget_and_request_format_use_the_documented_spellings() {
        assert!(toml_round_trip(Budget::Auto).contains("value = \"auto\""));
        let fixed = Budget::Fixed(NonZeroU64::new(8_192).unwrap());
        assert!(toml_round_trip(fixed).contains("value = 8192"));
        let parsed: Wrapped<Budget> = toml::from_str("value = \"auto\"").unwrap();
        assert_eq!(parsed.value, Budget::Auto);
        let parsed: Wrapped<Budget> = toml::from_str("value = 512").unwrap();
        assert_eq!(parsed.value, Budget::Fixed(NonZeroU64::new(512).unwrap()));
        assert!(toml::from_str::<Wrapped<Budget>>("value = 0").is_err());
        assert!(toml::from_str::<Wrapped<Budget>>("value = -4").is_err());
        assert!(toml::from_str::<Wrapped<Budget>>("value = \"lots\"").is_err());

        for (format, spelling) in [
            (RequestFormat::Auto, "value = \"auto\""),
            (
                RequestFormat::ReasoningEffort,
                "value = \"reasoning-effort\"",
            ),
            (
                RequestFormat::ReasoningEffortNested,
                "value = \"reasoning-effort-nested\"",
            ),
            (RequestFormat::ThinkingBudget, "value = \"thinking-budget\""),
            (
                RequestFormat::Custom("thinking.budget_tokens".into()),
                "value = \"custom:thinking.budget_tokens\"",
            ),
        ] {
            let text = toml_round_trip(format.clone());
            assert!(text.contains(spelling), "{format:?}: {text}");
        }
        let parsed: Wrapped<RequestFormat> = toml::from_str("value = \"thinking-budget\"").unwrap();
        assert_eq!(parsed.value, RequestFormat::ThinkingBudget);
        let parsed: Wrapped<RequestFormat> =
            toml::from_str("value = \"custom:reasoning.effort\"").unwrap();
        assert_eq!(
            parsed.value,
            RequestFormat::Custom("reasoning.effort".into())
        );
        // The externally tagged form is accepted for hand written files.
        let parsed: Wrapped<RequestFormat> =
            toml::from_str("value = { custom = \"thinking.budget_tokens\" }").unwrap();
        assert_eq!(
            parsed.value,
            RequestFormat::Custom("thinking.budget_tokens".into())
        );
        assert!(toml::from_str::<Wrapped<RequestFormat>>("value = \"custom:\"").is_err());
        assert!(toml::from_str::<Wrapped<RequestFormat>>("value = \"bogus\"").is_err());
        assert!(toml::from_str::<Wrapped<RequestFormat>>("value = { other = \"x\" }").is_err());
    }

    // B1-05
    #[test]
    fn example_config_still_parses_and_validates() {
        let config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.validate().expect("the example must validate");
        assert_eq!(config.default_model, "openai/gpt-4.1-mini");
        let (provider, model) = config.select(None).unwrap();
        assert!(matches!(provider.api, Api::Responses));
        assert_eq!(model, "gpt-4.1-mini");
        assert!(config.select(Some("openai-chat/gpt-4.1")).is_ok());
        assert_eq!(config.model_label("openai", "gpt-4.1-mini"), "GPT-4.1 mini");
        assert_eq!(
            config
                .model_settings("openai", "gpt-4.1-mini")
                .unwrap()
                .context_window,
            NonZeroU64::new(1_047_576)
        );
        // Saving the loaded example must produce a valid file again: no plain
        // value may end up after a sub-table.
        let text = toml_text(&config);
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    // B1-06
    #[test]
    fn validate_rejects_bad_provider_keys_and_credentials() {
        let mut config = valid_config();
        config.providers.insert("-dash".into(), bare_provider());
        assert!(validation_error(&config).contains("lowercase slug"));

        let mut config = valid_config();
        config.providers.insert("Upper".into(), bare_provider());
        assert!(validation_error(&config).contains("lowercase slug"));

        let mut config = valid_config();
        config
            .providers
            .insert("with_space".into(), bare_provider());
        assert!(validation_error(&config).contains("lowercase slug"));

        let mut config = valid_config();
        let provider = config.providers.get_mut("p").unwrap();
        provider.api_key = Some("sk-inline".into());
        provider.api_key_env = Some("OPENAI_API_KEY".into());
        assert!(validation_error(&config).contains("not both"));
        assert!(!validation_error(&config).contains("sk-inline"));

        for name in ["1BAD", "HAS-SPACE", "", "semi;colon"] {
            let mut config = valid_config();
            config.providers.get_mut("p").unwrap().api_key_env = Some(name.into());
            let error = validation_error(&config);
            assert!(error.contains("environment variable name"), "{error}");
        }

        // The shared `validate_base_url` message stays as it is for its other
        // callers; `Config::validate` reports an English sentence naming the
        // provider.
        let mut config = valid_config();
        config.providers.get_mut("p").unwrap().base_url = "ftp://example.com".into();
        let error = validation_error(&config);
        assert!(
            error.contains(
                "provider 'p' base_url 'ftp://example.com' must be an absolute http(s) URL"
            ),
            "{error}"
        );
        assert!(!error.contains("Invalid base_url"), "{error}");
    }

    // B1-07
    #[test]
    fn validate_rejects_bad_model_lists() {
        for models in [
            vec!["".to_string()],
            vec!["  ".to_string()],
            vec!["a b".to_string()],
            vec!["dup".to_string(), "dup".to_string()],
        ] {
            let mut config = valid_config();
            config.providers.get_mut("p").unwrap().models = models.clone();
            assert!(
                !validation_error(&config).is_empty(),
                "models must be rejected: {models:?}"
            );
        }

        let mut config = valid_config();
        config
            .providers
            .get_mut("p")
            .unwrap()
            .settings
            .insert("ghost".into(), ModelSettings::default());
        assert!(validation_error(&config).contains("unregistered model 'ghost'"));
    }

    // B1-08
    #[test]
    fn validate_rejects_inconsistent_token_limits() {
        let ok = settings_config_with(ModelSettings {
            context_window: NonZeroU64::new(1_000),
            max_input_tokens: NonZeroU64::new(1_000),
            max_output_tokens: NonZeroU64::new(500),
            default_output_tokens: NonZeroU64::new(500),
            ..ModelSettings::default()
        });
        ok.validate().expect("equal limits are allowed");

        for settings in [
            ModelSettings {
                context_window: NonZeroU64::new(1_000),
                max_input_tokens: NonZeroU64::new(1_001),
                ..ModelSettings::default()
            },
            ModelSettings {
                context_window: NonZeroU64::new(1_000),
                max_output_tokens: NonZeroU64::new(1_001),
                ..ModelSettings::default()
            },
            ModelSettings {
                max_output_tokens: NonZeroU64::new(100),
                default_output_tokens: NonZeroU64::new(101),
                ..ModelSettings::default()
            },
        ] {
            let error = validation_error(&settings_config_with(settings));
            assert!(error.contains("must not exceed"), "{error}");
        }
    }

    // B1-09
    #[test]
    fn validate_rejects_thinking_and_sampling_values() {
        let mapped = |efforts: Option<Vec<Effort>>, default_effort, mapping| {
            settings_config_with(ModelSettings {
                thinking: Some(Thinking {
                    efforts,
                    default_effort,
                    mapping,
                    ..Thinking::default()
                }),
                ..ModelSettings::default()
            })
        };
        let efforts = Some(vec![Effort::Low, Effort::High]);

        mapped(efforts.clone(), Some(Effort::High), BTreeMap::new())
            .validate()
            .expect("membership holds");
        assert!(
            validation_error(&mapped(efforts.clone(), Some(Effort::Max), BTreeMap::new()))
                .contains("default_effort 'max'")
        );
        assert!(
            validation_error(&mapped(
                efforts,
                None,
                BTreeMap::from([(Effort::Max, EffortValue::Tokens(1))])
            ))
            .contains("mapping for 'max'")
        );
        // Without an `efforts` list every effort key is allowed.
        mapped(
            None,
            Some(Effort::Max),
            BTreeMap::from([(Effort::Max, EffortValue::Omit)]),
        )
        .validate()
        .expect("no effort list means no membership rule");

        for advanced in [
            Advanced {
                temperature: Some(2.5),
                ..Advanced::default()
            },
            Advanced {
                temperature: Some(-0.1),
                ..Advanced::default()
            },
            Advanced {
                temperature: Some(f32::NAN),
                ..Advanced::default()
            },
            Advanced {
                top_p: Some(1.5),
                ..Advanced::default()
            },
        ] {
            let error = validation_error(&settings_config_with(ModelSettings {
                advanced: Some(advanced),
                ..ModelSettings::default()
            }));
            assert!(error.contains("must be between"), "{error}");
        }

        for pricing in [
            Pricing {
                input_per_million: Some(-0.1),
                ..Pricing::default()
            },
            Pricing {
                output_per_million: Some(f64::INFINITY),
                ..Pricing::default()
            },
            Pricing {
                cache_write_per_million: Some(f64::NAN),
                ..Pricing::default()
            },
        ] {
            let error = validation_error(&settings_config_with(ModelSettings {
                pricing: Some(pricing),
                ..ModelSettings::default()
            }));
            assert!(error.contains("finite non-negative"), "{error}");
        }
    }

    // B1-10
    #[test]
    fn validate_requires_a_resolvable_default_model() {
        Config::default().validate().expect("empty config is valid");

        // An empty `default_model` is valid even when providers are configured:
        // the app opens in local mode instead of refusing to start.
        let mut config = valid_config();
        config.default_model = String::new();
        config
            .validate()
            .expect("an empty default_model means local mode");

        // A provider that registers no model yet is valid as well.
        let mut config = valid_config();
        config.providers.get_mut("p").unwrap().models.clear();
        config.providers.get_mut("p").unwrap().settings.clear();
        config.default_model = String::new();
        config
            .validate()
            .expect("a provider without models is valid");

        let mut config = valid_config();
        config.default_model = "p/ghost".into();
        assert!(validation_error(&config).contains("default_model 'p/ghost'"));

        let config = Config {
            default_model: "p/test".into(),
            ..Config::default()
        };
        assert!(validation_error(&config).contains("default_model 'p/test'"));
    }

    // B1-11
    #[test]
    fn model_settings_helpers_insert_read_and_label() {
        let mut config = settings_config();
        assert_eq!(config.model_label("p", "test"), "GPT-4.1 mini");
        assert_eq!(
            config
                .model_settings("p", "test")
                .unwrap()
                .default_output_tokens,
            NonZeroU64::new(4_096)
        );
        assert!(config.model_settings("nope", "test").is_none());
        assert!(config.model_settings("p", "nope").is_none());
        assert_eq!(config.model_label("p", "nope"), "nope");

        config.model_settings_mut("p", "nope").description = Some("fresh".into());
        assert_eq!(
            config
                .model_settings("p", "nope")
                .unwrap()
                .description
                .as_deref(),
            Some("fresh")
        );
        // An unknown provider has no slot: the edit is discarded, not stored and
        // never a panic.
        let before = config.clone();
        config.model_settings_mut("nope", "test").display_name = Some("gone".into());
        assert_eq!(config, before);
        assert!(!config.providers.contains_key("nope"));
        assert!(config.model_settings("nope", "test").is_none());

        config.model_settings_mut("p", "test").display_name = None;
        assert_eq!(config.model_label("p", "test"), "test");
        config.model_settings_mut("p", "test").display_name = Some("   ".into());
        assert_eq!(config.model_label("p", "test"), "test");
    }

    // B1-12
    #[test]
    fn set_default_model_and_remove_model_repair_the_selection() {
        let mut config = valid_config();
        config.set_default_model("p", "test");
        assert_eq!(config.default_model, "p/test");

        let mut provider = bare_provider();
        provider.models = vec!["a".into(), "b".into()];
        provider.settings = BTreeMap::from([(
            "b".into(),
            ModelSettings {
                display_name: Some("B".into()),
                ..ModelSettings::default()
            },
        )]);
        let mut config = Config {
            default_model: "p/b".into(),
            providers: BTreeMap::from([("p".to_owned(), provider)]),
            ..Config::default()
        };

        // Removing a model that is not the default keeps the default.
        let mut other = config.clone();
        other.remove_model("p", "a");
        assert_eq!(other.default_model, "p/b");
        assert!(other.model_settings("p", "a").is_none());
        assert_eq!(other.providers["p"].models, vec!["b".to_owned()]);

        // Removing the default moves it to the first remaining model.
        config.remove_model("p", "b");
        assert_eq!(config.default_model, "p/a");
        assert_eq!(config.providers["p"].models, vec!["a".to_owned()]);
        assert!(config.providers["p"].settings.is_empty());

        // Removing the last model of the last provider clears the default.
        config.remove_model("p", "a");
        assert!(config.default_model.is_empty());

        // An unknown provider or model is a no-op that never panics.
        let mut config = settings_config();
        config.remove_model("ghost", "test");
        config.remove_model("p", "ghost");
        assert_eq!(config.default_model, "p/test");
        assert_eq!(config.providers["p"].models, vec!["test".to_owned()]);
    }

    // XDG-01
    #[test]
    fn resolve_config_path_follows_the_xdg_spec() {
        let home = Path::new("/home/user");
        let suffix = [CONFIG_DIR, CONFIG_FILE];

        // An absolute XDG base wins.
        let mut expected = PathBuf::from("/xdg/config");
        expected.extend(suffix);
        assert_eq!(
            resolve_config_path(Some(std::ffi::OsStr::new("/xdg/config")), home),
            expected
        );

        // A trailing slash is normalised away by `join`.
        assert_eq!(
            resolve_config_path(Some(std::ffi::OsStr::new("/xdg/config/")), home),
            expected
        );

        // A relative base is ignored per the specification.
        for relative in ["config", "./config", "../config"] {
            let mut fallback = home.join(".config");
            fallback.extend(suffix);
            assert_eq!(
                resolve_config_path(Some(std::ffi::OsStr::new(relative)), home),
                fallback,
                "{relative:?} must be ignored"
            );
        }

        // Empty and unset fall back to `~/.config`.
        let mut fallback = home.join(".config");
        fallback.extend(suffix);
        assert_eq!(
            resolve_config_path(Some(std::ffi::OsStr::new("")), home),
            fallback
        );
        assert_eq!(resolve_config_path(None, home), fallback);

        // The file always lives under the `nexi-agent` directory.
        let path = resolve_config_path(None, home);
        assert!(path.ends_with("nexi-agent/config.toml"), "{path:?}");
        assert!(!path.to_string_lossy().contains(".local"));
    }

    fn write_private(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = create_private(path).expect("file is created");
        use io::Write;
        file.write_all(SAMPLE_TOML.as_bytes()).unwrap();
        drop(file);
    }

    /// A tiny but valid configuration, used by the migration tests.
    const SAMPLE_TOML: &str = "default_model = \"acme/m1\"\n\n[providers.acme]\n\
        api = \"chat-completions\"\nbase_url = \"https://example.com/v1\"\n\
        models = [\"m1\"]\n";

    fn mode_of(path: &Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            0o600
        }
    }

    // XDG-02
    #[test]
    fn a_legacy_config_is_migrated_once_and_keeps_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let legacy = legacy_config_path(home);
        write_private(&legacy);
        let preferred = resolve_config_path(None, home);
        assert!(!preferred.exists());

        let chosen = adopt_config(preferred.clone(), legacy.clone());
        assert_eq!(chosen, preferred, "the XDG path is used after the move");
        assert!(!legacy.exists(), "the legacy file is gone");
        assert_eq!(fs::read_to_string(&preferred).unwrap(), SAMPLE_TOML);
        assert_eq!(mode_of(&preferred), 0o600, "the file stays private");
        assert_eq!(mode_of(preferred.parent().unwrap()), 0o700);

        // A second run is a no-op: the file already lives at the XDG path.
        assert_eq!(adopt_config(preferred.clone(), legacy), preferred);
        assert_eq!(fs::read_to_string(&preferred).unwrap(), SAMPLE_TOML);
    }

    // XDG-03
    #[test]
    fn an_existing_xdg_config_wins_and_the_legacy_file_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let legacy = legacy_config_path(home);
        write_private(&legacy);
        let preferred = resolve_config_path(None, home);
        write_private(&preferred);

        assert_eq!(adopt_config(preferred.clone(), legacy.clone()), preferred);
        assert!(legacy.exists(), "the legacy file is never removed");
        assert_eq!(fs::read_to_string(&legacy).unwrap(), SAMPLE_TOML);
        assert_eq!(fs::read_to_string(&preferred).unwrap(), SAMPLE_TOML);
    }

    // XDG-04
    #[test]
    fn a_blocked_migration_reads_the_legacy_file_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let legacy = legacy_config_path(home);
        write_private(&legacy);
        // `~/.config` is a regular file, so the XDG directory cannot be created
        // — the same failure path as a read-only directory or a permission
        // error, and it holds for root too.
        let base = home.join(".config");
        fs::write(&base, b"not a directory").unwrap();
        let preferred = resolve_config_path(None, home);

        let chosen = adopt_config(preferred.clone(), legacy.clone());
        assert_eq!(
            chosen, legacy,
            "the legacy path is read in place when the move fails"
        );
        assert!(!preferred.exists());
        assert_eq!(
            Config::load(&chosen)
                .unwrap()
                .expect("configuration")
                .default_model,
            "acme/m1"
        );
        assert_eq!(fs::read_to_string(&legacy).unwrap(), SAMPLE_TOML);
    }

    // XDG-05
    #[test]
    fn neither_file_present_resolves_to_the_xdg_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let preferred = resolve_config_path(None, home);
        assert_eq!(
            adopt_config(preferred.clone(), legacy_config_path(home)),
            preferred
        );
        assert!(
            !preferred.exists(),
            "nothing is created before the first save"
        );
    }
}
