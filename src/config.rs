pub(crate) mod cli;
use crate::chat::clean;
use crate::llm::Api;
use anyhow::{Context, Result, bail, ensure};
use rust_agent_tool::{ReadCeilings, ReadConfig};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_COMPACT_PERCENT: u8 = 75;

fn compact_trigger(window: u64, percent: u8) -> u64 {
    (u128::from(window) * u128::from(percent) / 100) as u64
}

pub(crate) fn compact_safety_cap(window: Option<u64>) -> u64 {
    compact_trigger(window.unwrap_or(DEFAULT_CONTEXT_WINDOW), 95)
}

pub const DEFAULT_SCROLL_LINES: u8 = 3;
pub const MIN_SCROLL_LINES: u8 = 1;
pub const MAX_SCROLL_LINES: u8 = 100;
pub const DEFAULT_PASTE_COLLAPSE_LINES: u32 = 30;
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 120;
pub const MIN_REQUEST_TIMEOUT_SECS: u64 = 1;
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = i64::MAX as u64;
pub const DEFAULT_MAX_RETRIES: u32 = 3;
pub const DEFAULT_MEMORY_ENABLED: bool = true;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCompactScope {
    #[default]
    Total,
    BodyAfterPrefix,
}

impl AutoCompactScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::BodyAfterPrefix => "body_after_prefix",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Notifications {
    Off,
    #[default]
    Unfocused,
    Always,
}

impl Notifications {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Unfocused => "unfocused",
            Self::Always => "always",
        }
    }
}

/// Visual section used to group flat top-level global settings in `/config`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingSection {
    Compaction,
    Interface,
    Requests,
    Subagents,
    Memory,
}

impl SettingSection {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Compaction => "Compaction",
            Self::Interface => "Interface",
            Self::Requests => "Requests",
            Self::Subagents => "Subagents",
            Self::Memory => "Memory",
        }
    }
}

/// Whether changing a global setting takes effect right away or on the next turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingEffect {
    Immediate,
    NextTurn,
}

/// Exhaustive identifier for every global setting exposed by `/config`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SettingId {
    AutoCompactThresholdPercent,
    AutoCompactScope,
    ScrollLines,
    PasteCollapseLines,
    Notifications,
    RequestTimeoutSecs,
    MaxRetries,
    SubagentModel,
    SubagentEffort,
    MemoryEnabled,
    SessionMemory,
}

/// Active model and session metadata used to compute live `/config` values and previews.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SettingContext {
    pub context_window: Option<u64>,
    pub session_memory: Option<bool>,
}

impl SettingContext {
    /// Returns `(window, is_explicit)`, falling back to [`DEFAULT_CONTEXT_WINDOW`]
    /// when the active model has no explicit `context_window`.
    pub const fn effective_window(self) -> (u64, bool) {
        match self.context_window {
            Some(window) => (window, true),
            None => (DEFAULT_CONTEXT_WINDOW, false),
        }
    }

    fn window_label(self) -> String {
        let (window, is_explicit) = self.effective_window();
        let size = format_window_size(window);
        if is_explicit {
            format!("{size} model")
        } else {
            format!("{size} default")
        }
    }
}

/// Live preview shown beneath the input hint while editing a `/config` setting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingPreview {
    pub text: String,
}

/// One selectable value of an enum-typed global setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnumOption {
    pub value: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

/// Display and accepted-suffix metadata for an integer-typed global setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegerUnit {
    pub singular: &'static str,
    pub plural: &'static str,
    pub spaced: bool,
    /// Trailing ASCII suffixes accepted (case-insensitively), longest first.
    pub aliases: &'static [&'static str],
}

/// Input shape and bounds of a global setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingKind {
    Enum(&'static [EnumOption]),
    Percent {
        min: u64,
        max: u64,
    },
    Integer {
        min: u64,
        max: u64,
        unit: Option<IntegerUnit>,
        zero_label: Option<&'static str>,
    },
    /// Registered model ID picked from the enabled models; `None` inherits.
    Model,
    /// Thinking effort picked from the target model's supported levels.
    Effort,
}

/// Declarative single-source-of-truth metadata for a global setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingSpec {
    pub id: SettingId,
    pub key: &'static str,
    pub section: SettingSection,
    pub label: &'static str,
    pub description: &'static str,
    pub keywords: &'static [&'static str],
    pub placeholder: &'static str,
    pub input_hint: &'static str,
    pub default_display: &'static str,
    pub kind: SettingKind,
    pub effect: SettingEffect,
}

const AUTO_COMPACT_SCOPE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: AutoCompactScope::Total.as_str(),
        label: "Full request",
        description: "Counts the entire latest request (instructions, tools, and messages).",
    },
    EnumOption {
        value: AutoCompactScope::BodyAfterPrefix.as_str(),
        label: "After initial input",
        description: "Counts only growth after the first input (full safety limit applies).",
    },
];

const NOTIFICATION_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: Notifications::Off.as_str(),
        label: "Off",
        description: "Disable notifications and the terminal bell.",
    },
    EnumOption {
        value: Notifications::Unfocused.as_str(),
        label: "Unfocused",
        description: "Notify only when the terminal reports that the tab lost focus.",
    },
    EnumOption {
        value: Notifications::Always.as_str(),
        label: "Always",
        description: "Notify even while this tab has focus.",
    },
];

const MEMORY_ENABLED_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: "on",
        label: "On",
        description: "Enable persistent project memory by default in every session.",
    },
    EnumOption {
        value: "off",
        label: "Off",
        description: "Disable persistent project memory by default (sessions can still opt in).",
    },
];

const SESSION_MEMORY_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: "global",
        label: "Global",
        description: "Follow the global memory setting for this session.",
    },
    EnumOption {
        value: "on",
        label: "On",
        description: "Enable persistent project memory for this session only.",
    },
    EnumOption {
        value: "off",
        label: "Off",
        description: "Disable persistent project memory for this session only.",
    },
];

const LINES_UNIT: IntegerUnit = IntegerUnit {
    singular: "line",
    plural: "lines",
    spaced: true,
    aliases: &["lines", "line"],
};

const SECONDS_UNIT: IntegerUnit = IntegerUnit {
    singular: "s",
    plural: "s",
    spaced: false,
    aliases: &["seconds", "second", "secs", "sec", "s"],
};

const RETRIES_UNIT: IntegerUnit = IntegerUnit {
    singular: "retry",
    plural: "retries",
    spaced: true,
    aliases: &["retries", "retry"],
};

/// Ordered registry of all global settings (Compaction -> Interface -> Requests).
pub const SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        id: SettingId::AutoCompactThresholdPercent,
        key: "model_auto_compact_threshold_percent",
        section: SettingSection::Compaction,
        label: "Compaction threshold",
        description: "Compact at this share of context during a turn or after a reply.",
        keywords: &[
            "context", "window", "memory", "tokens", "auto", "limit", "percent", "headroom",
        ],
        placeholder: "1–95, e.g. 85%",
        input_hint: "Enter 1–95% of the context window. Empty resets to 75%.",
        default_display: "75%",
        kind: SettingKind::Percent { min: 1, max: 95 },
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::AutoCompactScope,
        key: "model_auto_compact_token_limit_scope",
        section: SettingSection::Compaction,
        label: "Auto-compact scope",
        description: "Choose which tokens count toward the compaction threshold.",
        keywords: &["context", "prefix", "window"],
        placeholder: "",
        input_hint: "Press Space, Enter, or ←/→ to switch.",
        default_display: "Full request",
        kind: SettingKind::Enum(AUTO_COMPACT_SCOPE_OPTIONS),
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::ScrollLines,
        key: "scroll_lines",
        section: SettingSection::Interface,
        label: "Scroll lines",
        description: "Chat rows scrolled per mouse wheel step.",
        keywords: &["wheel", "mouse", "speed"],
        placeholder: "1–100 (default 3)",
        input_hint: "Enter a whole number from 1 to 100. Empty resets to 3.",
        default_display: "3 lines",
        kind: SettingKind::Integer {
            min: MIN_SCROLL_LINES as u64,
            max: MAX_SCROLL_LINES as u64,
            unit: Some(LINES_UNIT),
            zero_label: None,
        },
        effect: SettingEffect::Immediate,
    },
    SettingSpec {
        id: SettingId::PasteCollapseLines,
        key: "paste_collapse_lines",
        section: SettingSection::Interface,
        label: "Paste collapse lines",
        description: "Collapse pasted text into a compact chip over this many lines.",
        keywords: &["clipboard", "chip", "multiline"],
        placeholder: "e.g. 30 (0 = off)",
        input_hint: "0 or \"off\" disables (4,000-char limit stays). Empty resets to 30.",
        default_display: "30 lines",
        kind: SettingKind::Integer {
            min: 0,
            max: u32::MAX as u64,
            unit: Some(LINES_UNIT),
            zero_label: Some("off"),
        },
        effect: SettingEffect::Immediate,
    },
    SettingSpec {
        id: SettingId::Notifications,
        key: "notifications",
        section: SettingSection::Interface,
        label: "Notifications",
        description: "When to notify you after a reply or request failure.",
        keywords: &["bell", "alert", "desktop", "focus"],
        placeholder: "",
        input_hint: "Press Space, Enter, or ←/→ to switch.",
        default_display: "Unfocused",
        kind: SettingKind::Enum(NOTIFICATION_OPTIONS),
        effect: SettingEffect::Immediate,
    },
    SettingSpec {
        id: SettingId::RequestTimeoutSecs,
        key: "request_timeout_secs",
        section: SettingSection::Requests,
        label: "Request timeout",
        description: "Default HTTP timeout for provider requests (per-model overrides win).",
        keywords: &["rto", "http", "seconds", "network"],
        placeholder: "seconds, e.g. 120",
        input_hint: "Enter 1 or more seconds (e.g. 60 or 120s). Empty resets to 120s.",
        default_display: "120s",
        kind: SettingKind::Integer {
            min: MIN_REQUEST_TIMEOUT_SECS,
            max: MAX_REQUEST_TIMEOUT_SECS,
            unit: Some(SECONDS_UNIT),
            zero_label: None,
        },
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::MaxRetries,
        key: "max_retries",
        section: SettingSection::Requests,
        label: "Max retries",
        description: "Default retries for transient request failures (per-model overrides win).",
        keywords: &["retry", "backoff", "attempts", "network"],
        placeholder: "e.g. 3 (0 = off)",
        input_hint: "Enter 0 or \"off\" to disable retries. Empty resets to 3.",
        default_display: "3 retries",
        kind: SettingKind::Integer {
            min: 0,
            max: u32::MAX as u64,
            unit: Some(RETRIES_UNIT),
            zero_label: Some("off"),
        },
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::SubagentModel,
        key: "subagent_model",
        section: SettingSection::Subagents,
        label: "Subagent model",
        description: "Model new subagents use when spawn_agent omits model.",
        keywords: &["spawn", "delegate", "inherit", "team", "agent", "default"],
        placeholder: "Press Enter to choose a model",
        input_hint: "Press Enter to open the model selector.",
        default_display: "Inherit current model",
        kind: SettingKind::Model,
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::SubagentEffort,
        key: "subagent_effort",
        section: SettingSection::Subagents,
        label: "Subagent effort",
        description: "Thinking effort new subagents use with the configured model.",
        keywords: &["thinking", "reasoning", "spawn", "delegate", "default"],
        placeholder: "Press Enter to choose an effort",
        input_hint: "Press Enter to open the effort selector.",
        default_display: "Model default",
        kind: SettingKind::Effort,
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::MemoryEnabled,
        key: "memory_enabled",
        section: SettingSection::Memory,
        label: "Memory (global)",
        description: "Enable persistent per-project memory by default for all sessions.",
        keywords: &[
            "memory",
            "global",
            "persistent",
            "remember",
            "default",
            "project",
        ],
        placeholder: "",
        input_hint: "Press Space, Enter, or ←/→ to switch.",
        default_display: "On",
        kind: SettingKind::Enum(MEMORY_ENABLED_OPTIONS),
        effect: SettingEffect::NextTurn,
    },
    SettingSpec {
        id: SettingId::SessionMemory,
        key: "session_memory",
        section: SettingSection::Memory,
        label: "Memory (this session)",
        description: "Override persistent project memory for the current session only.",
        keywords: &[
            "memory",
            "session",
            "override",
            "persistent",
            "remember",
            "local",
        ],
        placeholder: "",
        input_hint: "Press Space, Enter, or ←/→ to switch.",
        default_display: "Global",
        kind: SettingKind::Enum(SESSION_MEMORY_OPTIONS),
        effect: SettingEffect::NextTurn,
    },
];

impl SettingSpec {
    /// Returns whether every whitespace-separated term in `query` matches at
    /// least one searchable field of this setting (case-insensitively).
    pub fn matches_query(&self, query: &str) -> bool {
        let mut terms = query.split_whitespace();
        let Some(first) = terms.next() else {
            return true;
        };
        let matches_term = |raw_term: &str| {
            let term = raw_term.to_lowercase();
            let has = |field: &str| field.to_lowercase().contains(&term);
            if has(self.label)
                || has(self.key)
                || has(self.section.title())
                || has(self.description)
                || self.keywords.iter().any(|keyword| has(keyword))
            {
                return true;
            }
            if let SettingKind::Enum(options) = self.kind {
                return options.iter().any(|option| {
                    has(option.label) || has(option.value) || has(option.description)
                });
            }
            false
        };
        matches_term(first) && terms.all(matches_term)
    }
}

/// Typed single-setting update persisted by [`Config::save_setting`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettingPatch {
    AutoCompactThresholdPercent(Option<u8>),
    AutoCompactScope(AutoCompactScope),
    Notifications(Notifications),
    ScrollLines(u8),
    PasteCollapseLines(u32),
    RequestTimeoutSecs(u64),
    MaxRetries(u32),
    SubagentModel(Option<String>),
    SubagentEffort(Option<Effort>),
    MemoryEnabled(bool),
    SessionMemory(Option<bool>),
}

impl SettingId {
    /// Returns the declarative specification for this setting. The lookup walks
    /// [`SETTINGS`], so reordering the list can never pair a setting with the
    /// wrong key or kind.
    pub fn spec(self) -> &'static SettingSpec {
        SETTINGS
            .iter()
            .find(|spec| spec.id == self)
            .expect("every SettingId is declared in SETTINGS")
    }

    pub fn is_session_only(self) -> bool {
        self == Self::SessionMemory
    }

    fn default_patch(self) -> SettingPatch {
        match self {
            Self::AutoCompactThresholdPercent => SettingPatch::AutoCompactThresholdPercent(None),
            Self::AutoCompactScope => SettingPatch::AutoCompactScope(AutoCompactScope::default()),
            Self::Notifications => SettingPatch::Notifications(Notifications::default()),
            Self::ScrollLines => SettingPatch::ScrollLines(DEFAULT_SCROLL_LINES),
            Self::PasteCollapseLines => {
                SettingPatch::PasteCollapseLines(DEFAULT_PASTE_COLLAPSE_LINES)
            }
            Self::RequestTimeoutSecs => {
                SettingPatch::RequestTimeoutSecs(DEFAULT_REQUEST_TIMEOUT_SECS)
            }
            Self::MaxRetries => SettingPatch::MaxRetries(DEFAULT_MAX_RETRIES),
            Self::SubagentModel => SettingPatch::SubagentModel(None),
            Self::SubagentEffort => SettingPatch::SubagentEffort(None),
            Self::MemoryEnabled => SettingPatch::MemoryEnabled(DEFAULT_MEMORY_ENABLED),
            Self::SessionMemory => SettingPatch::SessionMemory(None),
        }
    }

    fn parse_enum_value(self, value: &str) -> std::result::Result<SettingPatch, String> {
        let spec = self.spec();
        match self {
            Self::Notifications => match value {
                "off" => Ok(SettingPatch::Notifications(Notifications::Off)),
                "unfocused" => Ok(SettingPatch::Notifications(Notifications::Unfocused)),
                "always" => Ok(SettingPatch::Notifications(Notifications::Always)),
                _ => Err(enum_options_error(spec)),
            },
            Self::AutoCompactScope => match value {
                "total" => Ok(SettingPatch::AutoCompactScope(AutoCompactScope::Total)),
                "body_after_prefix" => Ok(SettingPatch::AutoCompactScope(
                    AutoCompactScope::BodyAfterPrefix,
                )),
                _ => Err(enum_options_error(spec)),
            },
            Self::MemoryEnabled => match value {
                "on" => Ok(SettingPatch::MemoryEnabled(true)),
                "off" => Ok(SettingPatch::MemoryEnabled(false)),
                _ => Err(enum_options_error(spec)),
            },
            Self::SessionMemory => match value {
                "global" => Ok(SettingPatch::SessionMemory(None)),
                "on" => Ok(SettingPatch::SessionMemory(Some(true))),
                "off" => Ok(SettingPatch::SessionMemory(Some(false))),
                _ => Err(enum_options_error(spec)),
            },
            Self::AutoCompactThresholdPercent
            | Self::ScrollLines
            | Self::PasteCollapseLines
            | Self::RequestTimeoutSecs
            | Self::MaxRetries
            | Self::SubagentModel
            | Self::SubagentEffort => Err(enum_options_error(spec)),
        }
    }

    /// Parses inline user input for this setting. Empty input or `"default"` resets to the default.
    pub fn parse_input(self, raw: &str) -> std::result::Result<SettingPatch, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
            return Ok(self.default_patch());
        }
        let spec = self.spec();
        match spec.kind {
            SettingKind::Enum(options) => {
                let matched = options.iter().find(|option| {
                    option.value.eq_ignore_ascii_case(trimmed)
                        || option.label.eq_ignore_ascii_case(trimmed)
                });
                match matched {
                    Some(option) => self.parse_enum_value(option.value),
                    None => Err(enum_options_error(spec)),
                }
            }
            SettingKind::Percent { min, max } => {
                if trimmed.eq_ignore_ascii_case("auto") {
                    return Ok(self.default_patch());
                }
                let body = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
                let percent = parse_bounded_u64(body, min, max, spec.label)? as u8;
                Ok(SettingPatch::AutoCompactThresholdPercent(Some(percent)))
            }
            SettingKind::Integer {
                min,
                max,
                unit,
                zero_label,
            } => {
                let value = if zero_label.is_some() && is_off_keyword(trimmed) {
                    0
                } else {
                    let body = match unit {
                        Some(unit) => strip_unit_suffix(trimmed, unit),
                        None => trimmed,
                    };
                    parse_bounded_u64(body, min, max, spec.label)?
                };
                let overflow_err = || range_error_message(min, max, spec.label, true);
                match self {
                    Self::ScrollLines => Ok(SettingPatch::ScrollLines(
                        u8::try_from(value).map_err(|_| overflow_err())?,
                    )),
                    Self::PasteCollapseLines => Ok(SettingPatch::PasteCollapseLines(
                        u32::try_from(value).map_err(|_| overflow_err())?,
                    )),
                    Self::RequestTimeoutSecs => Ok(SettingPatch::RequestTimeoutSecs(value)),
                    Self::MaxRetries => Ok(SettingPatch::MaxRetries(
                        u32::try_from(value).map_err(|_| overflow_err())?,
                    )),
                    Self::AutoCompactThresholdPercent
                    | Self::Notifications
                    | Self::AutoCompactScope
                    | Self::SubagentModel
                    | Self::SubagentEffort
                    | Self::MemoryEnabled
                    | Self::SessionMemory => {
                        unreachable!("non-integer setting matched SettingKind::Integer")
                    }
                }
            }
            // Model and effort rows are picked from the shared selector; they
            // have no typed input.
            SettingKind::Model | SettingKind::Effort => {
                Err(format!("Press Enter to choose {}", spec.label))
            }
        }
    }

    /// Advances an enum setting to its next option; returns `None` for non-enum settings.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn cycle_value(self, config: &Config) -> Option<SettingPatch> {
        self.cycle_value_for(config, SettingContext::default())
    }

    pub fn cycle_value_for(self, config: &Config, ctx: SettingContext) -> Option<SettingPatch> {
        self.step_value_for(config, ctx, 1)
    }

    /// Moves a selectable setting forward or backward by `delta` options, wrapping around.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn step_value(self, config: &Config, delta: isize) -> Option<SettingPatch> {
        self.step_value_for(config, SettingContext::default(), delta)
    }

    pub fn step_value_for(
        self,
        config: &Config,
        ctx: SettingContext,
        delta: isize,
    ) -> Option<SettingPatch> {
        let (options, index) = match self.spec().kind {
            SettingKind::Enum(values) => {
                let options = values
                    .iter()
                    .filter_map(|option| self.parse_enum_value(option.value).ok())
                    .collect::<Vec<_>>();
                let index = options
                    .iter()
                    .position(|patch| config.setting_matches_for(patch, ctx))
                    .unwrap_or(0);
                (options, index)
            }
            // Selector rows already mark the effective value, including when the
            // stored one is unset, stale, or unsupported.
            SettingKind::Model | SettingKind::Effort => {
                let rows = config.setting_choices(self);
                let index = rows.iter().position(|row| row.active).unwrap_or(0);
                (rows.into_iter().map(|row| row.patch).collect(), index)
            }
            _ => return None,
        };
        let len = isize::try_from(options.len()).ok()?;
        if len == 0 {
            return None;
        }
        let next = isize::try_from(index)
            .unwrap_or(0)
            .saturating_add(delta)
            .rem_euclid(len) as usize;
        let patch = options.get(next)?.clone();
        // Stepping onto the value already stored is not a change.
        (!config.setting_matches_for(&patch, ctx)).then_some(patch)
    }
}

impl SettingPatch {
    fn enum_value_str(&self) -> Option<&'static str> {
        match self {
            Self::AutoCompactScope(scope) => Some(scope.as_str()),
            Self::Notifications(mode) => Some(mode.as_str()),
            Self::MemoryEnabled(enabled) => Some(if *enabled { "on" } else { "off" }),
            Self::SessionMemory(None) => Some("global"),
            Self::SessionMemory(Some(true)) => Some("on"),
            Self::SessionMemory(Some(false)) => Some("off"),
            _ => None,
        }
    }

    fn enum_label(&self) -> Option<&'static str> {
        let SettingKind::Enum(options) = self.id().spec().kind else {
            return None;
        };
        let value = self.enum_value_str()?;
        options
            .iter()
            .find(|option| option.value == value)
            .map(|option| option.label)
    }

    /// Returns the identifier of the setting carried by this patch.
    pub fn id(&self) -> SettingId {
        match self {
            Self::AutoCompactThresholdPercent(_) => SettingId::AutoCompactThresholdPercent,
            Self::AutoCompactScope(_) => SettingId::AutoCompactScope,
            Self::Notifications(_) => SettingId::Notifications,
            Self::ScrollLines(_) => SettingId::ScrollLines,
            Self::PasteCollapseLines(_) => SettingId::PasteCollapseLines,
            Self::RequestTimeoutSecs(_) => SettingId::RequestTimeoutSecs,
            Self::MaxRetries(_) => SettingId::MaxRetries,
            Self::SubagentModel(_) => SettingId::SubagentModel,
            Self::SubagentEffort(_) => SettingId::SubagentEffort,
            Self::MemoryEnabled(_) => SettingId::MemoryEnabled,
            Self::SessionMemory(_) => SettingId::SessionMemory,
        }
    }

    /// Returns `true` when updating this setting requires rebuilding the active LLM client.
    pub fn affects_client(&self) -> bool {
        self.id().spec().effect == SettingEffect::NextTurn
    }

    fn is_default(&self) -> bool {
        *self == self.id().default_patch()
    }

    fn validate(&self) -> Result<()> {
        let spec = self.id().spec();
        match self {
            Self::AutoCompactThresholdPercent(Some(percent)) => {
                validate_setting_value(spec, u64::from(*percent))
            }
            Self::AutoCompactThresholdPercent(None)
            | Self::AutoCompactScope(_)
            | Self::Notifications(_) => Ok(()),
            Self::ScrollLines(lines) => validate_setting_value(spec, u64::from(*lines)),
            Self::PasteCollapseLines(lines) => validate_setting_value(spec, u64::from(*lines)),
            Self::RequestTimeoutSecs(secs) => validate_setting_value(spec, *secs),
            Self::MaxRetries(retries) => validate_setting_value(spec, u64::from(*retries)),
            Self::SubagentModel(None) => Ok(()),
            Self::SubagentModel(Some(model)) => {
                ensure!(!model.trim().is_empty(), "subagent_model must not be empty");
                ensure!(
                    !model.chars().any(char::is_whitespace),
                    "subagent_model must not contain whitespace"
                );
                ensure!(
                    !model.chars().any(char::is_control),
                    "subagent_model must not contain control characters"
                );
                Ok(())
            }
            Self::SubagentEffort(_) | Self::MemoryEnabled(_) | Self::SessionMemory(_) => Ok(()),
        }
    }

    fn apply(&self, doc: &mut toml_edit::DocumentMut) -> Result<()> {
        self.validate()?;
        if self.id().is_session_only() {
            bail!("session_memory is session-only and cannot be saved to config.toml");
        }
        let key = self.id().spec().key;
        if self.id() == SettingId::AutoCompactThresholdPercent {
            doc.remove("model_auto_compact_token_limit");
            doc.remove("model_post_turn_compact_threshold_percent");
        }
        if self.is_default() {
            doc.remove(key);
            return Ok(());
        }
        let value = match self {
            Self::AutoCompactThresholdPercent(Some(percent)) => i64::from(*percent).into(),
            Self::AutoCompactThresholdPercent(None) => unreachable!("default handled above"),
            Self::Notifications(mode) => toml_edit::Value::from(mode.as_str()),
            Self::AutoCompactScope(scope) => toml_edit::Value::from(scope.as_str()),
            Self::ScrollLines(lines) => i64::from(*lines).into(),
            Self::PasteCollapseLines(lines) => i64::from(*lines).into(),
            Self::RequestTimeoutSecs(secs) => u64_to_i64(*secs)?.into(),
            Self::MaxRetries(retries) => i64::from(*retries).into(),
            Self::SubagentModel(Some(model)) => toml_edit::Value::from(model.as_str()),
            Self::SubagentModel(None) => unreachable!("default handled above"),
            Self::SubagentEffort(Some(level)) => toml_edit::Value::from(level.as_str()),
            Self::SubagentEffort(None) => unreachable!("default handled above"),
            Self::MemoryEnabled(enabled) => toml_edit::Value::from(*enabled),
            Self::SessionMemory(_) => unreachable!("session-only handled above"),
        };
        set_value_preserving_decor(&mut doc[key], value);
        Ok(())
    }
}

fn format_grouped(value: u64) -> String {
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

fn format_window_size(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        format_grouped(tokens)
    }
}

/// Context window size for compact labels: `1M`, `200K`, `128K`, `2,048`.
///
/// Whole millions and whole thousands use the short form, anything else keeps
/// the exact number with thousands separators. Shared by the model picker and
/// the composer context meter so both read the same size for a model.
pub(crate) fn format_context(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}K", tokens / 1_000)
    } else {
        format_grouped(tokens)
    }
}

fn format_window_share(tokens: u64, window: u64) -> String {
    if window == 0 {
        return "0%".to_owned();
    }
    let percent = ((u128::from(tokens) * 100 + u128::from(window) / 2) / u128::from(window)) as u64;
    if percent == 0 && tokens > 0 {
        "<1%".to_owned()
    } else {
        format!("{percent}%")
    }
}

fn format_integer(value: u64, unit: Option<IntegerUnit>, zero_label: Option<&str>) -> String {
    if value == 0
        && let Some(label) = zero_label
    {
        return label.to_owned();
    }
    match unit {
        Some(unit) => {
            let suffix = if value == 1 {
                unit.singular
            } else {
                unit.plural
            };
            if unit.spaced {
                format!("{value} {suffix}")
            } else {
                format!("{value}{suffix}")
            }
        }
        None => value.to_string(),
    }
}

fn format_integer_setting(id: SettingId, value: u64) -> String {
    match id.spec().kind {
        SettingKind::Integer {
            unit, zero_label, ..
        } => format_integer(value, unit, zero_label),
        _ => value.to_string(),
    }
}

fn is_off_keyword(text: &str) -> bool {
    text.eq_ignore_ascii_case("off") || text.eq_ignore_ascii_case("none")
}

fn strip_unit_suffix(text: &str, unit: IntegerUnit) -> &str {
    unit.aliases
        .iter()
        .find_map(|suffix| strip_ascii_suffix(text, suffix))
        .unwrap_or(text)
        .trim()
}

fn enum_options_error(spec: &SettingSpec) -> String {
    let SettingKind::Enum(options) = spec.kind else {
        return format!("Invalid value for {}", spec.label);
    };
    let values = options
        .iter()
        .map(|option| option.value)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{} must be one of: {values}", spec.label)
}

fn strip_ascii_suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    if text.len() < suffix.len() {
        return None;
    }
    let split = text.len() - suffix.len();
    text.is_char_boundary(split)
        .then(|| (&text[..split], &text[split..]))
        .and_then(|(head, tail)| tail.eq_ignore_ascii_case(suffix).then_some(head))
}

fn is_negative_digits(text: &str) -> bool {
    text.strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn invalid_integer_message(min: u64, max: u64) -> String {
    if max >= u32::MAX as u64 {
        if min == 0 {
            "Enter 0 or a positive whole number".to_owned()
        } else {
            format!("Enter a whole number of at least {min}")
        }
    } else {
        format!("Enter a whole number between {min} and {max}")
    }
}

fn range_error_message(min: u64, max: u64, label: &str, too_high: bool) -> String {
    if max >= u32::MAX as u64 {
        if too_high {
            format!("{label} is too large")
        } else {
            invalid_integer_message(min, max)
        }
    } else {
        format!("{label} must be between {min} and {max}")
    }
}

fn parse_bounded_u64(
    text: &str,
    min: u64,
    max: u64,
    label: &str,
) -> std::result::Result<u64, String> {
    if text.is_empty() {
        return Err(invalid_integer_message(min, max));
    }
    if is_negative_digits(text) {
        return Err(range_error_message(min, max, label, false));
    }
    if !text.chars().all(|c| c.is_ascii_digit()) {
        return Err(invalid_integer_message(min, max));
    }
    let value: u64 = text
        .parse()
        .map_err(|_| range_error_message(min, max, label, true))?;
    if value < min {
        return Err(range_error_message(min, max, label, false));
    }
    if value > max {
        return Err(range_error_message(min, max, label, true));
    }
    Ok(value)
}

fn validate_setting_value(spec: &SettingSpec, value: u64) -> Result<()> {
    match spec.kind {
        SettingKind::Percent { min, max } | SettingKind::Integer { min, max, .. } => {
            ensure!(
                (min..=max).contains(&value),
                "{} must be between {min} and {max}",
                spec.key
            );
            Ok(())
        }
        SettingKind::Enum(_) | SettingKind::Model | SettingKind::Effort => Ok(()),
    }
}

fn default_command_output_limit_bytes() -> u32 {
    crate::commands::log::READ_LIMIT as u32
}

fn is_default_command_output_limit_bytes(value: &u32) -> bool {
    *value == default_command_output_limit_bytes()
}

/// The cap is the log reader's own range: below it a result cannot carry both
/// ends and its metadata, above it one page would be too large for a model.
fn validate_command_output_limit_bytes(value: u32) -> Result<()> {
    let (min, max) = (
        crate::commands::log::MIN_OUTPUT_LIMIT as u32,
        crate::commands::log::MAX_OUTPUT_LIMIT as u32,
    );
    ensure!(
        (min..=max).contains(&value),
        "command_output_limit_bytes must be between {min} and {max}"
    );
    Ok(())
}

/// Default byte cap for one model-facing tool result. Four times the command
/// reader's default, because file reads fill their own larger budget.
fn default_tool_result_limit_bytes() -> u32 {
    crate::llm::results::DEFAULT_LIMIT as u32
}

fn is_default_tool_result_limit_bytes(value: &u32) -> bool {
    *value == default_tool_result_limit_bytes()
}

/// The cap shares the command log reader's range so stored pages stay bounded
/// the same way, and a preview can always carry both ends plus its marker.
fn validate_tool_result_limit_bytes(value: u32) -> Result<()> {
    let (min, max) = (
        crate::commands::log::MIN_OUTPUT_LIMIT as u32,
        crate::commands::log::MAX_OUTPUT_LIMIT as u32,
    );
    ensure!(
        (min..=max).contains(&value),
        "tool_result_limit_bytes must be between {min} and {max}"
    );
    Ok(())
}

/// Floors the read tool enforces on its own budgets. Its ceilings come from
/// `ReadCeilings`, so the configuration accepts exactly the crate's range.
const MIN_READ_MAX_LINES: u32 = 1;
const MIN_READ_MAX_LINE_BYTES: u32 = 1;
const MIN_READ_MAX_OUTPUT_BYTES: u32 = 320;
const MIN_READ_MAX_IMAGE_BYTES: u32 = 1;

/// The four read budgets default to `ReadConfig::new`, so an unconfigured
/// session keeps the crate's behavior.
fn default_read_max_lines() -> u32 {
    ReadConfig::new().max_lines()
}

fn is_default_read_max_lines(value: &u32) -> bool {
    *value == default_read_max_lines()
}

fn validate_read_max_lines(value: u32) -> Result<()> {
    let (min, max) = (MIN_READ_MAX_LINES, ReadCeilings::default().max_lines);
    ensure!(
        (min..=max).contains(&value),
        "read_max_lines must be between {min} and {max}"
    );
    Ok(())
}

fn default_read_max_line_bytes() -> u32 {
    ReadConfig::new().max_line_bytes()
}

fn is_default_read_max_line_bytes(value: &u32) -> bool {
    *value == default_read_max_line_bytes()
}

fn validate_read_max_line_bytes(value: u32) -> Result<()> {
    let (min, max) = (
        MIN_READ_MAX_LINE_BYTES,
        ReadCeilings::default().max_line_bytes,
    );
    ensure!(
        (min..=max).contains(&value),
        "read_max_line_bytes must be between {min} and {max}"
    );
    Ok(())
}

fn default_read_max_output_bytes() -> u32 {
    ReadConfig::new().max_output_bytes() as u32
}

fn is_default_read_max_output_bytes(value: &u32) -> bool {
    *value == default_read_max_output_bytes()
}

fn validate_read_max_output_bytes(value: u32) -> Result<()> {
    let (min, max) = (
        MIN_READ_MAX_OUTPUT_BYTES,
        ReadCeilings::default().max_output_bytes as u32,
    );
    ensure!(
        (min..=max).contains(&value),
        "read_max_output_bytes must be between {min} and {max}"
    );
    Ok(())
}

fn default_read_max_image_bytes() -> u32 {
    ReadConfig::new().max_image_bytes() as u32
}

fn is_default_read_max_image_bytes(value: &u32) -> bool {
    *value == default_read_max_image_bytes()
}

fn validate_read_max_image_bytes(value: u32) -> Result<()> {
    let (min, max) = (
        MIN_READ_MAX_IMAGE_BYTES,
        ReadCeilings::default().max_image_bytes as u32,
    );
    ensure!(
        (min..=max).contains(&value),
        "read_max_image_bytes must be between {min} and {max}"
    );
    Ok(())
}

fn default_scroll_lines() -> u8 {
    DEFAULT_SCROLL_LINES
}

fn is_default_scroll_lines(value: &u8) -> bool {
    *value == DEFAULT_SCROLL_LINES
}

fn default_paste_collapse_lines() -> u32 {
    DEFAULT_PASTE_COLLAPSE_LINES
}

fn is_default_paste_collapse_lines(value: &u32) -> bool {
    *value == DEFAULT_PASTE_COLLAPSE_LINES
}

fn default_request_timeout_secs() -> u64 {
    DEFAULT_REQUEST_TIMEOUT_SECS
}

fn is_default_request_timeout_secs(value: &u64) -> bool {
    *value == DEFAULT_REQUEST_TIMEOUT_SECS
}

fn default_max_retries() -> u32 {
    DEFAULT_MAX_RETRIES
}

fn is_default_max_retries(value: &u32) -> bool {
    *value == DEFAULT_MAX_RETRIES
}

fn default_memory_enabled() -> bool {
    DEFAULT_MEMORY_ENABLED
}

fn is_default_memory_enabled(value: &bool) -> bool {
    *value == DEFAULT_MEMORY_ENABLED
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "RawConfig")]
pub struct Config {
    #[serde(default)]
    pub default_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_auto_compact_token_limit: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_auto_compact_threshold_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub model_auto_compact_token_limit_scope: AutoCompactScope,
    #[serde(default, skip_serializing_if = "is_default")]
    pub notifications: Notifications,
    #[serde(
        default = "default_scroll_lines",
        skip_serializing_if = "is_default_scroll_lines"
    )]
    pub scroll_lines: u8,
    #[serde(
        default = "default_paste_collapse_lines",
        skip_serializing_if = "is_default_paste_collapse_lines"
    )]
    pub paste_collapse_lines: u32,
    /// Byte cap for one model-facing command result: the `exec` result and one
    /// `command_output` page. Global only.
    #[serde(
        default = "default_command_output_limit_bytes",
        skip_serializing_if = "is_default_command_output_limit_bytes"
    )]
    pub command_output_limit_bytes: u32,
    /// Byte cap for one model-facing tool result before the full text is
    /// stored in the session and previewed. Global only; `exec` and the command
    /// tools keep their own cap.
    #[serde(
        default = "default_tool_result_limit_bytes",
        skip_serializing_if = "is_default_tool_result_limit_bytes"
    )]
    pub tool_result_limit_bytes: u32,
    /// Budgets for one `read` call. Global only: every agent of a session reads
    /// with the same limits. Defaults mirror the crate's `ReadConfig::new`.
    #[serde(
        default = "default_read_max_lines",
        skip_serializing_if = "is_default_read_max_lines"
    )]
    pub read_max_lines: u32,
    /// Maximum bytes kept from one line before `[line truncated]` is added.
    #[serde(
        default = "default_read_max_line_bytes",
        skip_serializing_if = "is_default_read_max_line_bytes"
    )]
    pub read_max_line_bytes: u32,
    /// Maximum bytes of numbered text one `read` call returns.
    #[serde(
        default = "default_read_max_output_bytes",
        skip_serializing_if = "is_default_read_max_output_bytes"
    )]
    pub read_max_output_bytes: u32,
    /// Maximum bytes of one image a `read` call returns.
    #[serde(
        default = "default_read_max_image_bytes",
        skip_serializing_if = "is_default_read_max_image_bytes"
    )]
    pub read_max_image_bytes: u32,
    #[serde(
        default = "default_request_timeout_secs",
        skip_serializing_if = "is_default_request_timeout_secs"
    )]
    pub request_timeout_secs: u64,
    #[serde(
        default = "default_max_retries",
        skip_serializing_if = "is_default_max_retries"
    )]
    pub max_retries: u32,
    #[serde(
        default = "default_memory_enabled",
        skip_serializing_if = "is_default_memory_enabled"
    )]
    pub memory_enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_overrides: BTreeMap<String, Effort>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub presets: BTreeMap<String, ModelSettings>,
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

impl Default for Config {
    fn default() -> Self {
        Self {
            default_model: String::new(),
            subagent_model: None,
            subagent_effort: None,
            model_auto_compact_token_limit: None,
            model_auto_compact_threshold_percent: None,
            model_auto_compact_token_limit_scope: AutoCompactScope::default(),
            notifications: Notifications::default(),
            scroll_lines: DEFAULT_SCROLL_LINES,
            paste_collapse_lines: DEFAULT_PASTE_COLLAPSE_LINES,
            command_output_limit_bytes: default_command_output_limit_bytes(),
            tool_result_limit_bytes: default_tool_result_limit_bytes(),
            read_max_lines: default_read_max_lines(),
            read_max_line_bytes: default_read_max_line_bytes(),
            read_max_output_bytes: default_read_max_output_bytes(),
            read_max_image_bytes: default_read_max_image_bytes(),
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            max_retries: DEFAULT_MAX_RETRIES,
            memory_enabled: DEFAULT_MEMORY_ENABLED,
            effort_overrides: BTreeMap::new(),
            presets: BTreeMap::new(),
            providers: BTreeMap::new(),
            scratch: ModelSettings::default(),
        }
    }
}

/// Equality ignores the private scratch slot: it only ever holds a discarded
/// edit and is not part of the configuration on disk.
impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        self.default_model == other.default_model
            && self.subagent_model == other.subagent_model
            && self.subagent_effort == other.subagent_effort
            && self.model_auto_compact_token_limit == other.model_auto_compact_token_limit
            && self.model_auto_compact_threshold_percent
                == other.model_auto_compact_threshold_percent
            && self.model_auto_compact_token_limit_scope
                == other.model_auto_compact_token_limit_scope
            && self.notifications == other.notifications
            && self.scroll_lines == other.scroll_lines
            && self.paste_collapse_lines == other.paste_collapse_lines
            && self.command_output_limit_bytes == other.command_output_limit_bytes
            && self.tool_result_limit_bytes == other.tool_result_limit_bytes
            && self.read_max_lines == other.read_max_lines
            && self.read_max_line_bytes == other.read_max_line_bytes
            && self.read_max_output_bytes == other.read_max_output_bytes
            && self.read_max_image_bytes == other.read_max_image_bytes
            && self.request_timeout_secs == other.request_timeout_secs
            && self.max_retries == other.max_retries
            && self.memory_enabled == other.memory_enabled
            && self.effort_overrides == other.effort_overrides
            && self.presets == other.presets
            && self.providers == other.providers
    }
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

/// Selectable thinking efforts for `settings` in canonical [`Effort::ALL`] order,
/// deduplicated and excluding disabled or `EffortValue::Unsupported` entries.
pub fn available_efforts(settings: Option<&ModelSettings>) -> Vec<Effort> {
    Effort::ALL
        .into_iter()
        .filter(|&level| supports_effort(settings, level))
        .collect()
}

/// Resolved subagent defaults from `/config`: a canonical model plus the
/// effort configured for it. Unavailable models or unsupported efforts fall
/// back to inheriting.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SubagentDefaults {
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

/// One selectable row of an effort selector: the model default (`None`) or a
/// supported level, with the payload detail the target model would send.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EffortOption {
    pub level: Option<Effort>,
    pub value: String,
    pub detail: String,
}

impl EffortOption {
    /// Row label shared by the `/effort` picker and the `/config` selector.
    pub(crate) fn label(&self) -> String {
        self.level.map_or("Default", Effort::label).to_owned()
    }
}

/// One selectable model row shared by the `/models` picker and the `/config`
/// subagent model selector, so both surfaces list the same models in the same
/// order with the same labels and details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ModelChoice {
    /// Canonical `provider/model` identifier stored in config or used as an override.
    pub id: String,
    /// Display name, falling back to the bare model identifier.
    pub name: String,
    /// Provider display name rendered in the muted value column.
    pub provider: String,
    /// Detail line: `ID  provider/model`.
    pub detail: String,
}

/// One selectable row of a `Model`/`Effort` setting selector, shared by the
/// `/models` and `/effort` pickers and the `/config` panel so every surface
/// renders the same rows for the same config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SettingChoice {
    pub label: String,
    /// Muted value column (provider name or thinking payload).
    pub value: String,
    /// Detail line for the highlighted row.
    pub detail: String,
    /// Marks the row matching the effective value.
    pub active: bool,
    pub patch: SettingPatch,
}

impl Config {
    /// The global trigger defaults to 75% of the raw window. Explicit limits may
    /// raise it up to 95%. Use the projection fallback for missing window metadata.
    pub fn auto_compact_limit(&self, window: Option<u64>) -> u64 {
        match self.model_auto_compact_token_limit {
            Some(limit) => limit.get().min(compact_safety_cap(window)),
            None => compact_trigger(
                window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
                self.model_auto_compact_threshold_percent
                    .unwrap_or(DEFAULT_COMPACT_PERCENT),
            ),
        }
    }

    /// Expand presets and resolve logical effort overrides without changing provider defaults.
    pub fn with_efforts(&self) -> Self {
        let mut runtime = self.clone();
        for provider in runtime.providers.values_mut() {
            for settings in provider.settings.values_mut() {
                if let Some(base) = settings
                    .preset
                    .as_deref()
                    .and_then(|name| self.presets.get(name))
                {
                    *settings = settings.merge_over(base);
                }
            }
        }
        for (id, level) in &self.effort_overrides {
            if let Some((key, model)) = id.split_once('/')
                && self.select(Some(id)).is_ok()
                && supports_effort(runtime.model_settings(key, model), *level)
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

    fn setting_value(&self, id: SettingId) -> SettingPatch {
        self.setting_value_for(id, SettingContext::default())
    }

    fn setting_value_for(&self, id: SettingId, ctx: SettingContext) -> SettingPatch {
        match id {
            SettingId::AutoCompactThresholdPercent => {
                SettingPatch::AutoCompactThresholdPercent(self.model_auto_compact_threshold_percent)
            }
            SettingId::AutoCompactScope => {
                SettingPatch::AutoCompactScope(self.model_auto_compact_token_limit_scope)
            }
            SettingId::Notifications => SettingPatch::Notifications(self.notifications),
            SettingId::ScrollLines => SettingPatch::ScrollLines(self.scroll_lines),
            SettingId::PasteCollapseLines => {
                SettingPatch::PasteCollapseLines(self.paste_collapse_lines)
            }
            SettingId::RequestTimeoutSecs => {
                SettingPatch::RequestTimeoutSecs(self.request_timeout_secs)
            }
            SettingId::MaxRetries => SettingPatch::MaxRetries(self.max_retries),
            SettingId::SubagentModel => SettingPatch::SubagentModel(self.subagent_model.clone()),
            SettingId::SubagentEffort => SettingPatch::SubagentEffort(self.subagent_effort),
            SettingId::MemoryEnabled => SettingPatch::MemoryEnabled(self.memory_enabled),
            SettingId::SessionMemory => SettingPatch::SessionMemory(ctx.session_memory),
        }
    }

    /// Resolves the active model's effective `context_window` (including preset merge)
    /// for `/config` display and live preview calculations.
    pub fn setting_context(&self, model_override: Option<&str>) -> SettingContext {
        let selection = model_override.unwrap_or(&self.default_model);
        let resolved = if let Ok((_, model)) = self.select(model_override) {
            selection
                .split_once('/')
                .map(|(provider, _)| (provider, model))
        } else if let Some(name) = model_override.filter(|name| !name.contains('/')) {
            let mut matches = self.providers.iter().filter_map(|(key, provider)| {
                provider
                    .models
                    .iter()
                    .find(|id| id.as_str() == name)
                    .map(|model| (key.as_str(), model.as_str()))
            });
            match (matches.next(), matches.next()) {
                (Some(found), None) => Some(found),
                _ => None,
            }
        } else {
            None
        };
        let context_window = resolved
            .and_then(|(provider, model)| self.effective_model_settings(provider, model))
            .and_then(|settings| settings.context_window)
            .map(NonZeroU64::get);
        SettingContext {
            context_window,
            session_memory: None,
        }
    }

    /// Returns the selected option index for an enum setting, or `None` otherwise.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn selected_enum_index(&self, id: SettingId) -> Option<usize> {
        self.selected_enum_index_for(id, SettingContext::default())
    }

    pub fn selected_enum_index_for(&self, id: SettingId, ctx: SettingContext) -> Option<usize> {
        let SettingKind::Enum(options) = id.spec().kind else {
            return None;
        };
        let current = self.setting_value_for(id, ctx).enum_value_str()?;
        options.iter().position(|option| option.value == current)
    }

    /// Returns the description of the currently selected option for an enum setting.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn selected_enum_description(&self, id: SettingId) -> Option<&'static str> {
        self.selected_enum_description_for(id, SettingContext::default())
    }

    pub fn selected_enum_description_for(
        &self,
        id: SettingId,
        ctx: SettingContext,
    ) -> Option<&'static str> {
        let SettingKind::Enum(options) = id.spec().kind else {
            return None;
        };
        self.selected_enum_index_for(id, ctx)
            .and_then(|index| options.get(index))
            .map(|option| option.description)
    }

    /// Formats the current display value of `id` for the `/config` view using `ctx`.
    pub fn format_setting_for(&self, id: SettingId, ctx: SettingContext) -> String {
        let spec = id.spec();
        match (self.setting_value_for(id, ctx), spec.kind) {
            (SettingPatch::AutoCompactThresholdPercent(percent), _) => {
                if self.model_auto_compact_token_limit.is_some() {
                    let share = format_window_share(
                        self.auto_compact_limit(ctx.context_window),
                        ctx.effective_window().0,
                    );
                    format!("{share} (legacy)")
                } else {
                    format!("{}%", percent.unwrap_or(DEFAULT_COMPACT_PERCENT))
                }
            }
            (patch, SettingKind::Enum(_)) => patch
                .enum_label()
                .expect("registered enum value")
                .to_owned(),
            (SettingPatch::ScrollLines(lines), _) => format_integer_setting(id, u64::from(lines)),
            (SettingPatch::PasteCollapseLines(lines), _) => {
                format_integer_setting(id, u64::from(lines))
            }
            (SettingPatch::RequestTimeoutSecs(secs), _) => format_integer_setting(id, secs),
            (SettingPatch::MaxRetries(retries), _) => {
                format_integer_setting(id, u64::from(retries))
            }
            (SettingPatch::SubagentModel(None), _) => spec.default_display.to_owned(),
            (SettingPatch::SubagentModel(Some(model)), _) => clean(&model).replace('\n', " "),
            (SettingPatch::SubagentEffort(None), _) => spec.default_display.to_owned(),
            (SettingPatch::SubagentEffort(Some(level)), _) => level.label().to_owned(),
            _ => unreachable!("setting value matches its SettingKind"),
        }
    }

    /// Formats the secondary browse-mode detail line for `id` using `ctx`.
    pub fn setting_detail_note(&self, id: SettingId, ctx: SettingContext) -> String {
        let spec = id.spec();
        let effect = match spec.effect {
            SettingEffect::Immediate => "Applies immediately",
            SettingEffect::NextTurn => "Applies next turn",
        };
        let win_label = ctx.window_label();
        match self.setting_value_for(id, ctx) {
            SettingPatch::AutoCompactThresholdPercent(_) => {
                let trigger = format_grouped(self.auto_compact_limit(ctx.context_window));
                if self.model_auto_compact_token_limit.is_some() {
                    format!("Legacy limit: {trigger} tokens · Enter a percentage to replace it")
                } else {
                    format!("Triggers at {trigger} tokens ({win_label}) · Default: 75% · Next turn")
                }
            }
            SettingPatch::AutoCompactScope(scope) => {
                format!(
                    "Config: {} · Default: {} · {effect}",
                    scope.as_str(),
                    spec.default_display
                )
            }
            SettingPatch::Notifications(_)
            | SettingPatch::ScrollLines(_)
            | SettingPatch::PasteCollapseLines(_)
            | SettingPatch::RequestTimeoutSecs(_)
            | SettingPatch::MaxRetries(_)
            | SettingPatch::MemoryEnabled(_) => {
                format!("Default: {} · {effect}", spec.default_display)
            }
            SettingPatch::SessionMemory(None) => {
                let global = if self.memory_enabled { "On" } else { "Off" };
                format!("Effective: {global} (from global) · {effect}")
            }
            SettingPatch::SessionMemory(Some(_)) => {
                format!("Overrides global for this session · {effect}")
            }
            SettingPatch::SubagentModel(None) => {
                format!("Default: {} · {effect}", spec.default_display)
            }
            SettingPatch::SubagentModel(Some(model)) => {
                if self.resolve_model(&model).is_ok() {
                    format!("Applies to new subagents · {effect}")
                } else {
                    format!("Unavailable; subagents inherit · {effect}")
                }
            }
            SettingPatch::SubagentEffort(None) => {
                format!("Default: {} · {effect}", spec.default_display)
            }
            SettingPatch::SubagentEffort(Some(_)) => {
                if self.subagent_default_model().is_none() {
                    format!("Ignored while subagents inherit · {effect}")
                } else if self.subagent_default_effort().is_some() {
                    format!("Configured effort for new subagents · {effect}")
                } else {
                    format!("Unsupported; falls back to model default · {effect}")
                }
            }
        }
    }

    /// Formats a live preview for inline edit input `raw`, returning `None` while
    /// `raw` is incomplete or invalid.
    pub fn preview_setting_input(
        &self,
        id: SettingId,
        raw: &str,
        ctx: SettingContext,
    ) -> Option<SettingPreview> {
        let patch = id.parse_input(raw).ok()?;
        let (window, _) = ctx.effective_window();
        let win_label = ctx.window_label();
        let preview = match patch {
            SettingPatch::AutoCompactThresholdPercent(percent) => {
                let percent = percent.unwrap_or(DEFAULT_COMPACT_PERCENT);
                let trigger = compact_trigger(window, percent);
                SettingPreview {
                    text: format!(
                        "→ {percent}% of {win_label} = {} tokens",
                        format_grouped(trigger)
                    ),
                }
            }
            SettingPatch::AutoCompactScope(_)
            | SettingPatch::Notifications(_)
            | SettingPatch::MemoryEnabled(_)
            | SettingPatch::SessionMemory(_) => {
                let label = patch.enum_label()?;
                SettingPreview {
                    text: format!("→ {label}"),
                }
            }
            SettingPatch::ScrollLines(lines) => SettingPreview {
                text: format!(
                    "→ {} per wheel step",
                    format_integer_setting(id, u64::from(lines))
                ),
            },
            SettingPatch::PasteCollapseLines(0) => SettingPreview {
                text: "→ off (line limit disabled)".to_owned(),
            },
            SettingPatch::PasteCollapseLines(lines) => SettingPreview {
                text: format!(
                    "→ collapse over {}",
                    format_integer_setting(id, u64::from(lines))
                ),
            },
            SettingPatch::RequestTimeoutSecs(secs) => SettingPreview {
                text: format!("→ {} timeout", format_integer_setting(id, secs)),
            },
            SettingPatch::MaxRetries(0) => SettingPreview {
                text: "→ off (retries disabled)".to_owned(),
            },
            SettingPatch::MaxRetries(retries) => SettingPreview {
                text: format!("→ {}", format_integer_setting(id, u64::from(retries))),
            },
            // Only typed kinds reach here; selector rows are never previewed.
            SettingPatch::SubagentModel(_) | SettingPatch::SubagentEffort(_) => return None,
        };
        Some(preview)
    }

    /// Returns the initial editable text when opening an inline editor for `id`.
    /// Default values start empty so users can type directly against the ghost placeholder.
    pub fn format_setting_input(&self, id: SettingId) -> String {
        if self.setting_is_default_for(id, SettingContext::default()) {
            return String::new();
        }
        self.setting_text(id)
    }

    fn setting_text(&self, id: SettingId) -> String {
        match self.setting_value(id) {
            SettingPatch::AutoCompactThresholdPercent(None) => String::new(),
            SettingPatch::AutoCompactThresholdPercent(Some(percent)) => percent.to_string(),
            SettingPatch::Notifications(mode) => mode.as_str().to_owned(),
            SettingPatch::AutoCompactScope(scope) => scope.as_str().to_owned(),
            SettingPatch::MemoryEnabled(enabled) => if enabled { "on" } else { "off" }.to_owned(),
            SettingPatch::SessionMemory(None) => "global".to_owned(),
            SettingPatch::SessionMemory(Some(true)) => "on".to_owned(),
            SettingPatch::SessionMemory(Some(false)) => "off".to_owned(),
            SettingPatch::ScrollLines(lines) => lines.to_string(),
            SettingPatch::PasteCollapseLines(lines) => lines.to_string(),
            SettingPatch::RequestTimeoutSecs(secs) => secs.to_string(),
            SettingPatch::MaxRetries(retries) => retries.to_string(),
            // Selector rows have no inline editor.
            SettingPatch::SubagentModel(_) | SettingPatch::SubagentEffort(_) => String::new(),
        }
    }

    /// Returns `true` when `id` currently equals `patch`.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn setting_matches(&self, patch: &SettingPatch) -> bool {
        self.setting_matches_for(patch, SettingContext::default())
    }

    pub fn setting_matches_for(&self, patch: &SettingPatch, ctx: SettingContext) -> bool {
        if patch.id() == SettingId::AutoCompactThresholdPercent
            && self.model_auto_compact_token_limit.is_some()
        {
            return false;
        }
        self.setting_value_for(patch.id(), ctx) == *patch
    }

    /// Returns `true` when `id` currently equals its built-in default value.
    #[cfg(test)]
    #[allow(dead_code, reason = "convenience wrapper for tests")]
    pub fn setting_is_default(&self, id: SettingId) -> bool {
        self.setting_is_default_for(id, SettingContext::default())
    }

    pub fn setting_is_default_for(&self, id: SettingId, ctx: SettingContext) -> bool {
        self.setting_matches_for(&id.default_patch(), ctx)
    }

    /// Atomically updates a single global setting on disk while preserving
    /// comments, formatting, and concurrent edits to every other key.
    ///
    /// Creates missing parent directories with mode `0o700`, skips creating an
    /// empty file when `path` is absent and `patch` already equals its default,
    /// removes the key when reset to its default, and validates the full
    /// configuration before saving.
    pub fn save_setting(path: &Path, patch: SettingPatch) -> Result<Self> {
        use toml_edit::DocumentMut;
        patch.validate()?;
        if !path.exists() && patch.is_default() {
            return Ok(Self::default());
        }
        let (target, lock_dir) = if path.exists() {
            let resolved = path.canonicalize()?;
            let lock_dir = non_empty_parent(&resolved).to_path_buf();
            (resolved, lock_dir)
        } else {
            let lock_dir = non_empty_parent(path).to_path_buf();
            ensure_private_parent(&lock_dir)?;
            (path.to_path_buf(), lock_dir)
        };
        let directory = crate::platform::directory_lock(&lock_dir)
            .with_context(|| lock_dir.display().to_string())?;
        directory
            .lock()
            .with_context(|| lock_dir.display().to_string())?;
        let (existed, mut doc) = match fs::read_to_string(&target) {
            Ok(text) => (
                true,
                text.parse::<DocumentMut>()
                    .map_err(|_| anyhow::anyhow!("Invalid TOML in configuration"))?,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (false, DocumentMut::new()),
            Err(error) => return Err(error.into()),
        };
        patch.apply(&mut doc)?;
        let text = doc.to_string();
        if !existed && text.is_empty() {
            return Ok(Self::default());
        }
        let updated: Self =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid configuration"))?;
        updated.validate()?;
        Self::save_text(&target, &text)?;
        Ok(updated)
    }

    /// Edit only the selected key in the latest file, preserving comments and other CLI edits.
    pub fn save_choice(&self, path: &Path, effort_model: Option<&str>) -> Result<()> {
        use toml_edit::{DocumentMut, Item};
        let resolved = path.canonicalize()?;
        let path = resolved.as_path();
        let directory =
            crate::platform::directory_lock(path.parent().context("Missing config directory")?)?;
        directory.lock()?;
        let mut doc = fs::read_to_string(path)?
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Invalid TOML in configuration"))?;
        if let Some(id) = effort_model {
            let (provider_key, model_id) = id
                .split_once('/')
                .context("Use the provider/model format")?;
            let target = self.effort_overrides.get(id).copied();
            if let Some(provider_item) = doc
                .get_mut("providers")
                .and_then(Item::as_table_like_mut)
                .and_then(|providers| providers.get_mut(provider_key))
            {
                let provider_table = provider_item
                    .as_table_like_mut()
                    .with_context(|| format!("Expected a table for provider '{provider_key}'"))?;
                patch_model_effort(provider_table, id, model_id, target)?;
            } else if target.is_some() {
                bail!("Unknown provider: {provider_key}");
            }
            remove_legacy_effort_key(&mut doc, id);
        } else if self.default_model.is_empty() {
            doc.remove("default_model");
        } else {
            set_string_preserving_decor(&mut doc["default_model"], &self.default_model);
        }
        let text = doc.to_string();
        let updated: Config =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid configuration"))?;
        updated.validate()?;
        Self::save_text(path, &text)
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
    /// Optional top-level preset name from `[presets]` to inherit unset fields from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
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

/// Cross-field rules for one model's settings or a preset. Every message starts
/// with `label` so the wizard can show it unchanged.
fn validate_settings_labeled(label: &str, settings: &ModelSettings) -> Result<()> {
    if let (Some(max_input), Some(window)) = (settings.max_input_tokens, settings.context_window) {
        ensure!(
            max_input <= window,
            "{label}: max_input_tokens must not exceed context_window"
        );
    }
    if let (Some(max_output), Some(window)) = (settings.max_output_tokens, settings.context_window)
    {
        ensure!(
            max_output <= window,
            "{label}: max_output_tokens must not exceed context_window"
        );
    }
    if let (Some(default_output), Some(max_output)) =
        (settings.default_output_tokens, settings.max_output_tokens)
    {
        ensure!(
            default_output <= max_output,
            "{label}: default_output_tokens must not exceed max_output_tokens"
        );
    }
    if let Some(thinking) = &settings.thinking
        && let Some(efforts) = &thinking.efforts
    {
        if let Some(default_effort) = thinking.default_effort {
            ensure!(
                efforts.contains(&default_effort),
                "{label}: default_effort '{}' is not one of the supported efforts",
                default_effort.as_str()
            );
        }
        for effort in thinking.mapping.keys() {
            ensure!(
                efforts.contains(effort),
                "{label}: thinking mapping for '{}' has no supported effort",
                effort.as_str()
            );
        }
    }
    if let Some(advanced) = &settings.advanced {
        if let Some(temperature) = advanced.temperature {
            ensure!(
                (0.0..=2.0).contains(&temperature),
                "{label}: temperature must be between 0.0 and 2.0"
            );
        }
        if let Some(top_p) = advanced.top_p {
            ensure!(
                (0.0..=1.0).contains(&top_p),
                "{label}: top_p must be between 0.0 and 1.0"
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
                    "{label}: pricing {field} must be a finite non-negative number"
                );
            }
        }
    }
    Ok(())
}

/// Cross-field rules for one model's settings.
fn validate_settings(provider: &str, model: &str, settings: &ModelSettings) -> Result<()> {
    validate_settings_labeled(&format!("provider '{provider}' model '{model}'"), settings)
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

    /// Validates endpoint URL and authentication fields for this provider.
    ///
    /// Shared by [`Config::validate`] and lazy per-provider client construction.
    pub(crate) fn validate_connection(&self, key: &str) -> Result<()> {
        // Include the provider key so users can locate the invalid URL.
        if validate_base_url(&self.base_url).is_err() {
            bail!(
                "provider '{key}' base_url '{}' must be an absolute http(s) URL without query or fragment",
                self.base_url
            );
        }
        ensure!(
            !(self.api_key.is_some() && self.api_key_env.is_some()),
            "provider '{key}' must set either api_key or api_key_env, not both"
        );
        if let Some(name) = self.api_key_env.as_deref() {
            ensure!(
                valid_env_name(name),
                "provider '{key}' api_key_env '{name}' is not a valid environment variable name"
            );
        }
        Ok(())
    }
}

/// Canonical provider and model identifier resolved from a requested model name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedModel {
    pub provider_key: String,
    pub model_id: String,
    pub canonical: String,
}

impl ResolvedModel {
    fn new(provider_key: &str, model_id: &str) -> Self {
        Self {
            provider_key: provider_key.to_owned(),
            model_id: model_id.to_owned(),
            canonical: format!("{provider_key}/{model_id}"),
        }
    }
}

/// Public input and output token pricing exposed by [`RegisteredModel`].
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct ModelPricing {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
}

/// Sanitized catalog entry for an enabled model registered in `config.toml`.
///
/// Omits secrets and provider transport details (`api_key`, environment variable
/// values, `headers`, `base_url`, and `extra_params`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct RegisteredModel {
    pub id: String,
    pub provider: String,
    pub provider_name: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub api: String,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_modalities: Option<Vec<String>>,
    pub thinking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub efforts: Vec<String>,
    pub tool_calling: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

fn trimmed_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Introspection reason used when a provider's API key environment variable is
/// missing or blank. Providers without one are always available.
fn provider_unavailable_reason(provider: &Provider) -> Option<String> {
    provider.api_key_env.as_deref().and_then(|env| {
        std::env::var(env)
            .ok()
            .is_none_or(|value| value.trim().is_empty())
            .then(|| format!("Environment variable {env} is not set"))
    })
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
        validate_command_output_limit_bytes(self.command_output_limit_bytes)?;
        validate_tool_result_limit_bytes(self.tool_result_limit_bytes)?;
        validate_read_max_lines(self.read_max_lines)?;
        validate_read_max_line_bytes(self.read_max_line_bytes)?;
        validate_read_max_output_bytes(self.read_max_output_bytes)?;
        validate_read_max_image_bytes(self.read_max_image_bytes)?;
        validate_compact_threshold(
            self.model_auto_compact_threshold_percent,
            self.model_auto_compact_token_limit,
        )?;
        for spec in SETTINGS {
            self.setting_value(spec.id).validate()?;
        }
        for (name, preset) in &self.presets {
            ensure!(
                valid_provider_key(name),
                "preset '{name}' key must be a lowercase slug: letters, digits and dashes without a leading or trailing dash"
            );
            ensure!(
                preset.preset.is_none(),
                "preset '{name}' must not reference another preset"
            );
            validate_settings_labeled(&format!("preset '{name}'"), preset)?;
        }
        for (key, provider) in &self.providers {
            ensure!(
                valid_provider_key(key),
                "provider '{key}' key must be a lowercase slug: letters, digits and dashes without a leading or trailing dash"
            );
            provider.validate_connection(key)?;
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
                    !model.chars().any(char::is_control),
                    "provider '{key}' model id '{model}' must not contain control characters"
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
                if let Some(preset_name) = settings.preset.as_deref() {
                    ensure!(
                        self.presets.contains_key(preset_name),
                        "provider '{key}' model '{model}': unknown preset '{preset_name}'"
                    );
                }
                let effective = self
                    .effective_model_settings(key, model)
                    .unwrap_or_else(|| settings.clone());
                validate_settings(key, model, &effective)?;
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

    /// Preset inherited by `model`, when it references one that exists.
    #[allow(dead_code, reason = "used by wizard metadata refresh and detail views")]
    pub fn preset_settings(&self, provider: &str, model: &str) -> Option<&ModelSettings> {
        let name = self.model_settings(provider, model)?.preset.as_deref()?;
        self.presets.get(name)
    }

    /// Effective settings for `model` after merging its referenced preset (if any).
    /// Returns `None` when the model has no recorded settings entry.
    pub fn effective_model_settings(&self, provider: &str, model: &str) -> Option<ModelSettings> {
        let raw = self.model_settings(provider, model)?;
        Some(
            match raw
                .preset
                .as_deref()
                .and_then(|name| self.presets.get(name))
            {
                Some(base) => raw.merge_over(base),
                None => raw.clone(),
            },
        )
    }

    /// Prune default-equivalent `auto` / `enabled = true` fields (relative to
    /// the model's preset when set, or global defaults otherwise), empty
    /// sub-tables, empty `ModelSettings` entries, and orphan `effort_overrides`
    /// keys for unregistered models. Keeps `capabilities.tool_calling = "auto"`
    /// unpruned so hand-edited pins stay intact during metadata refresh.
    #[allow(
        dead_code,
        reason = "called before saving from the wizard and in tests"
    )]
    pub fn normalize(&mut self) {
        for preset in self.presets.values_mut() {
            prune_model_settings(preset, None);
        }
        let presets = &self.presets;
        for provider in self.providers.values_mut() {
            for settings in provider.settings.values_mut() {
                let base = settings
                    .preset
                    .as_deref()
                    .and_then(|name| presets.get(name));
                prune_model_settings(settings, base);
            }
            provider.settings.retain(|_, settings| !settings.is_empty());
        }
        let providers = &self.providers;
        self.effort_overrides.retain(|id, _| {
            id.split_once('/').is_some_and(|(key, model)| {
                providers
                    .get(key)
                    .is_some_and(|provider| provider.models.iter().any(|entry| entry == model))
            })
        });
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

    /// Label to show for a model: the effective display name when it carries
    /// one (including from its preset), otherwise the id itself.
    #[allow(dead_code, reason = "labels the model lists")]
    pub fn model_label(&self, provider: &str, model: &str) -> String {
        match self.effective_model_settings(provider, model) {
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

    /// Removes a model id, its settings entry, and any saved effort override,
    /// then repairs `default_model` with the same rule the wizard uses after
    /// deleting a provider.
    #[allow(dead_code, reason = "backs the `Delete model` action")]
    pub fn remove_model(&mut self, provider: &str, model: &str) {
        if let Some(entry) = self.providers.get_mut(provider) {
            entry.models.retain(|id| id != model);
            entry.settings.remove(model);
        }
        self.effort_overrides.remove(&format!("{provider}/{model}"));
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

    /// Writes the configuration atomically in the compact strict TOML 1.0
    /// layout, locking the parent directory, preserving comments and formatting
    /// on unchanged sections when an existing valid file is present, and
    /// creating the file with mode `0o600` on unix.
    ///
    /// Call [`Config::normalize`] beforehand when redundant defaults should be
    /// pruned; `save` preserves `self` faithfully (except dropping orphan
    /// `effort_overrides` entries for unregistered models, which have no model
    /// entry to attach to).
    ///
    /// Settings count as changed when they differ from the file on disk. Editors
    /// that hold a snapshot should prefer [`Config::save_edits`].
    #[allow(
        dead_code,
        reason = "complete-config writer used by tests; editors diff with save_edits"
    )]
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_with_base(path, None)
    }

    /// Saves only the settings that differ from `baseline`: the configuration the
    /// editor started from. Settings another session changed in the meantime keep
    /// their saved value, while this editor's own edits are applied on top of the
    /// current file, so comments and formatting elsewhere survive.
    pub fn save_edits(&self, path: &Path, baseline: &Self) -> Result<()> {
        self.save_with_base(path, Some(baseline))
    }

    fn save_with_base(&self, path: &Path, baseline: Option<&Self>) -> Result<()> {
        let parent = non_empty_parent(path);
        fs::create_dir_all(parent).with_context(|| parent.display().to_string())?;
        let resolved = if path.exists() {
            path.canonicalize()?
        } else {
            path.to_path_buf()
        };
        let target = resolved.as_path();
        let lock_dir = non_empty_parent(target);
        let directory = crate::platform::directory_lock(lock_dir)
            .with_context(|| lock_dir.display().to_string())?;
        directory
            .lock()
            .with_context(|| lock_dir.display().to_string())?;
        // An existing file must stay intact when it cannot be read or parsed:
        // rebuilding it from this snapshot would drop comments and unrelated edits.
        let doc = match fs::read_to_string(target) {
            Ok(existing) => {
                let mut doc = existing
                    .parse::<toml_edit::DocumentMut>()
                    .with_context(|| {
                        format!(
                            "{} is not valid TOML; the file was left unchanged",
                            target.display()
                        )
                    })?;
                let old: Config = toml::from_str(&existing).with_context(|| {
                    format!(
                        "{} is not a valid configuration; the file was left unchanged",
                        target.display()
                    )
                })?;
                // Without a baseline the file itself is the reference, so every
                // difference between `self` and disk is written.
                self.patch_document(&mut doc, baseline.unwrap_or(&old))?;
                doc
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.to_document()?,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not read {}; the file was left unchanged",
                        target.display()
                    )
                });
            }
        };
        Self::save_text(target, &doc.to_string())
    }

    fn save_text(path: &Path, text: &str) -> Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = path.symlink_metadata()
            && meta.is_file()
            && private_config!(meta, path)
            && meta.len() == text.len() as u64
            && fs::read(path).is_ok_and(|old| old == text.as_bytes())
        {
            return Ok(());
        }
        let parent = non_empty_parent(path);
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

    fn is_model_disabled(&self, provider: &str, model: &str) -> bool {
        self.effective_model_settings(provider, model)
            .is_some_and(|settings| settings.enabled == Some(false))
    }

    /// Parses a user- or tool-supplied thinking effort spelling.
    pub(crate) fn parse_effort(raw: &str) -> Result<Effort> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty(),
            "Thinking effort must be non-empty or omitted to inherit"
        );
        Effort::parse(trimmed).with_context(|| {
            format!(
                "Unknown thinking effort '{trimmed}'. Valid values: off, minimal, low, medium, high, xhigh, max."
            )
        })
    }

    /// Apply a launch override to this in-memory configuration only.
    pub(crate) fn apply_effort(&mut self, model: Option<&str>, level: Effort) -> Result<()> {
        let target = self.resolve_cli_model(model.unwrap_or(&self.default_model))?;
        self.validate_effort(&target.provider_key, &target.model_id, level)?;
        self.effort_overrides.insert(target.canonical, level);
        Ok(())
    }

    /// Validates that `level` is selectable for `(provider_key, model_id)` under
    /// its effective (preset-merged) thinking settings.
    pub(crate) fn validate_effort(
        &self,
        provider_key: &str,
        model_id: &str,
        level: Effort,
    ) -> Result<()> {
        let effective = self.effective_model_settings(provider_key, model_id);
        if supports_effort(effective.as_ref(), level) {
            return Ok(());
        }
        let supported = available_efforts(effective.as_ref());
        if supported.is_empty() {
            bail!("Thinking effort is not supported for '{provider_key}/{model_id}'.");
        }
        bail!(
            "Thinking effort '{}' is not supported for '{provider_key}/{model_id}'. Supported values: {}.",
            level.as_str(),
            supported
                .iter()
                .map(|effort| effort.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    /// Resolves the effective configured thinking effort for `canonical` using
    /// pre-resolved (preset-merged) `effective` settings. Produces identical
    /// results on raw and [`Config::with_efforts`]-expanded configs.
    pub(crate) fn effective_effort_for_settings(
        &self,
        canonical: &str,
        effective: &ModelSettings,
    ) -> Option<String> {
        let thinking_cfg = effective.thinking.as_ref();
        let thinking_disabled = thinking_cfg.is_some_and(|t| t.support == Some(Tristate::Disabled));
        let override_effort = self
            .effort_overrides
            .get(canonical)
            .copied()
            .filter(|level| supports_effort(Some(effective), *level));
        let default_effort = thinking_cfg
            .and_then(|t| t.default_effort)
            .filter(|level| supports_effort(Some(effective), *level));
        let legacy_effort = (!thinking_disabled)
            .then(|| trimmed_non_empty(effective.reasoning_effort.as_deref()))
            .flatten();
        override_effort
            .or(default_effort)
            .map(|level| level.as_str().to_owned())
            .or(legacy_effort)
    }

    /// Resolves the effective configured thinking effort for a registered
    /// canonical `provider/model` identifier.
    pub(crate) fn model_effort(&self, canonical: &str) -> Option<String> {
        let (_, model_id) = self.select(Some(canonical)).ok()?;
        let (provider_key, _) = canonical.split_once('/')?;
        let effective = self
            .effective_model_settings(provider_key, model_id)
            .unwrap_or_default();
        self.effective_effort_for_settings(canonical, &effective)
    }

    /// Returns sanitized metadata for all enabled registered models, ordered
    /// alphabetically by provider key and by insertion order within each provider.
    pub(crate) fn registered_models(&self) -> Vec<RegisteredModel> {
        self.enabled_models()
            .map(|(key, provider, model_id, effective)| {
                let id = format!("{key}/{model_id}");
                let unavailable_reason = provider_unavailable_reason(provider);
                let available = unavailable_reason.is_none();
                let settings_ref = Some(&effective);
                let api = effective.api.unwrap_or(provider.api).as_str().to_owned();
                let thinking_cfg = effective.thinking.as_ref();
                let supported_efforts = available_efforts(settings_ref);
                let effort = self.effective_effort_for_settings(&id, &effective);
                let thinking = match thinking_cfg.and_then(|t| t.support) {
                    Some(Tristate::Disabled) => false,
                    Some(Tristate::Enabled) => true,
                    Some(Tristate::Auto) | None => {
                        effort
                            .as_deref()
                            .is_some_and(|raw| !raw.eq_ignore_ascii_case("off"))
                            || thinking_cfg.is_some_and(|t| {
                                (t.efforts.is_some()
                                    && supported_efforts.iter().any(|&level| level != Effort::Off))
                                    || t.budget.and_then(Budget::tokens).is_some()
                            })
                    }
                };
                let efforts = supported_efforts
                    .into_iter()
                    .map(|level| level.as_str().to_owned())
                    .collect();
                let tool_calling = settings_ref
                    .and_then(|s| s.capabilities.as_ref())
                    .and_then(|c| c.tool_calling)
                    .is_none_or(Tristate::resolve);
                let pricing = settings_ref.and_then(|s| s.pricing.as_ref()).and_then(|p| {
                    if p.input_per_million.is_none() && p.output_per_million.is_none() {
                        None
                    } else {
                        Some(ModelPricing {
                            input_per_million: p.input_per_million,
                            output_per_million: p.output_per_million,
                        })
                    }
                });
                let input_modalities = settings_ref
                    .and_then(|s| s.input_modalities.as_deref())
                    .map(|list| {
                        list.iter()
                            .copied()
                            .map(|modality| modality_str(modality).to_owned())
                            .collect()
                    });
                let output_modalities = settings_ref
                    .and_then(|s| s.output_modalities.as_deref())
                    .map(|list| {
                        list.iter()
                            .copied()
                            .map(|modality| modality_str(modality).to_owned())
                            .collect()
                    });
                RegisteredModel {
                    id,
                    provider: key.to_owned(),
                    provider_name: provider.display(key).to_owned(),
                    model: model_id.to_owned(),
                    display_name: trimmed_non_empty(
                        settings_ref.and_then(|s| s.display_name.as_deref()),
                    ),
                    description: trimmed_non_empty(
                        settings_ref.and_then(|s| s.description.as_deref()),
                    ),
                    api,
                    available,
                    unavailable_reason,
                    context_window: settings_ref
                        .and_then(|s| s.context_window)
                        .map(NonZeroU64::get),
                    max_input_tokens: settings_ref
                        .and_then(|s| s.max_input_tokens)
                        .map(NonZeroU64::get),
                    max_output_tokens: settings_ref
                        .and_then(|s| s.max_output_tokens)
                        .map(NonZeroU64::get),
                    input_modalities,
                    output_modalities,
                    thinking,
                    effort,
                    efforts,
                    tool_calling,
                    pricing,
                }
            })
            .collect()
    }

    /// Enabled models in configuration order with their effective settings: the
    /// single source for picker rows ([`Config::model_choices`]) and for the
    /// full metadata of [`Config::registered_models`].
    fn enabled_models(&self) -> impl Iterator<Item = (&str, &Provider, &str, ModelSettings)> + '_ {
        let config = self;
        self.providers.iter().flat_map(move |(key, provider)| {
            provider.models.iter().filter_map(move |model| {
                let effective = config
                    .effective_model_settings(key, model)
                    .unwrap_or_default();
                (effective.enabled != Some(false)).then_some((
                    key.as_str(),
                    provider,
                    model.as_str(),
                    effective,
                ))
            })
        })
    }

    /// Resolves a requested canonical (`provider/model`) or unique bare model ID
    /// against enabled registered models.
    pub(crate) fn resolve_model(&self, requested: &str) -> Result<ResolvedModel> {
        self.resolve_model_with_hint(requested, "Call list_models")
    }

    pub(crate) fn resolve_cli_model(&self, requested: &str) -> Result<ResolvedModel> {
        self.resolve_model_with_hint(requested, "Run 'nexi models'")
    }

    fn resolve_model_with_hint(&self, requested: &str, hint: &str) -> Result<ResolvedModel> {
        let trimmed = requested.trim();
        ensure!(
            !trimmed.is_empty(),
            "Model name must not be empty. {hint} to see available models."
        );
        if let Ok((_, model)) = self.select(Some(trimmed))
            && let Some((key, _)) = trimmed.split_once('/')
        {
            ensure!(
                !self.is_model_disabled(key, model),
                "Model '{key}/{model}' is disabled"
            );
            return Ok(ResolvedModel::new(key, model));
        }
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        for (key, provider) in &self.providers {
            if provider.models.iter().any(|model| model == trimmed) {
                if self.is_model_disabled(key, trimmed) {
                    disabled.push(key.as_str());
                } else {
                    enabled.push(key.as_str());
                }
            }
        }
        if let [key] = enabled.as_slice() {
            return Ok(ResolvedModel::new(key, trimmed));
        }
        if !enabled.is_empty() {
            let candidates: Vec<String> = enabled
                .into_iter()
                .map(|key| format!("{key}/{trimmed}"))
                .collect();
            bail!(
                "Model '{trimmed}' is ambiguous; use one of: {}",
                candidates.join(", ")
            );
        }
        if let [key] = disabled.as_slice() {
            bail!("Model '{key}/{trimmed}' is disabled");
        }
        if !disabled.is_empty() {
            let candidates: Vec<String> = disabled
                .into_iter()
                .map(|key| format!("{key}/{trimmed}"))
                .collect();
            bail!(
                "Model '{trimmed}' is disabled (matches: {})",
                candidates.join(", ")
            );
        }
        bail!("Model '{trimmed}' is not registered in config.toml. {hint} to see available models.")
    }

    /// Canonical model new subagents use when `spawn_agent` omits `model`.
    /// Returns `None` when unset or when the configured model is no longer
    /// registered and enabled, so spawning falls back to inheriting.
    pub(crate) fn subagent_default_model(&self) -> Option<String> {
        let configured = self.subagent_model.as_deref()?;
        self.resolve_model(configured)
            .ok()
            .map(|resolved| resolved.canonical)
    }

    /// Effort configured for new subagents using [`Config::subagent_default_model`].
    /// Returns `None` when unset, when no subagent model applies, or when the
    /// configured level is unsupported by that model (spawns then use its default).
    pub(crate) fn subagent_default_effort(&self) -> Option<Effort> {
        let level = self.subagent_effort?;
        let model = self.subagent_default_model()?;
        let (provider, model_id) = model.split_once('/')?;
        supports_effort(
            self.effective_model_settings(provider, model_id).as_ref(),
            level,
        )
        .then_some(level)
    }

    /// Resolved subagent defaults applied at spawn time and reflected in the
    /// team prompt and `spawn_agent` schema.
    pub(crate) fn subagent_defaults(&self) -> SubagentDefaults {
        let Some(model) = self.subagent_default_model() else {
            return SubagentDefaults::default();
        };
        SubagentDefaults {
            model: Some(model),
            effort: self.subagent_default_effort(),
        }
    }

    /// Selector rows for a `Model`/`Effort` setting: the reset row first
    /// (`Inherit current model`, or the model default), then every enabled model
    /// or supported effort level of the target model. The `/models` and
    /// `/effort` pickers and the `/config` panel all render these rows, and
    /// [`SettingId::step_value`] cycles the same order.
    pub(crate) fn setting_choices(&self, id: SettingId) -> Vec<SettingChoice> {
        match id {
            SettingId::SubagentModel => {
                let active = self.subagent_default_model();
                std::iter::once(SettingChoice {
                    label: "Inherit current model".to_owned(),
                    value: String::new(),
                    detail: "New subagents inherit your current model and effort.".to_owned(),
                    active: active.is_none(),
                    patch: SettingPatch::SubagentModel(None),
                })
                .chain(self.model_choices().into_iter().map(|choice| {
                    let current = active.as_deref() == Some(choice.id.as_str());
                    SettingChoice {
                        patch: SettingPatch::SubagentModel(Some(choice.id)),
                        label: choice.name,
                        value: choice.provider,
                        detail: choice.detail,
                        active: current,
                    }
                }))
                .collect()
            }
            SettingId::SubagentEffort => {
                let Some(model) = self.subagent_default_model() else {
                    return vec![SettingChoice {
                        label: "Default".to_owned(),
                        value: String::new(),
                        detail: "Choose a Subagent model first; effort applies to it.".to_owned(),
                        active: true,
                        patch: SettingPatch::SubagentEffort(None),
                    }];
                };
                let active = self.subagent_default_effort();
                self.subagent_effort_options(&model)
                    .into_iter()
                    .map(|option| SettingChoice {
                        label: option.label(),
                        value: option.value.clone(),
                        detail: option.detail.clone(),
                        active: option.level == active,
                        patch: SettingPatch::SubagentEffort(option.level),
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Effort selector rows for a canonical model: `None` (the model's
    /// configured default) followed by every supported level, each previewing
    /// the exact thinking payload the model's API sends.
    pub(crate) fn effort_options(&self, canonical: &str) -> Vec<EffortOption> {
        self.effort_rows(canonical, false)
    }

    /// Effort rows for the subagent effort selector: its model default previews
    /// the payload a subagent actually sends, so a per-model effort override is
    /// resolved exactly as [`Config::with_efforts`] does at runtime.
    fn subagent_effort_options(&self, canonical: &str) -> Vec<EffortOption> {
        self.effort_rows(canonical, true)
    }

    fn effort_rows(&self, canonical: &str, resolve_overrides: bool) -> Vec<EffortOption> {
        let Some((provider_key, model_id)) = canonical.split_once('/') else {
            return Vec::new();
        };
        let Ok((provider, _)) = self.select(Some(canonical)) else {
            return Vec::new();
        };
        let mut settings = self
            .effective_model_settings(provider_key, model_id)
            .unwrap_or_default();
        if resolve_overrides
            && let Some(level) = self
                .effort_overrides
                .get(canonical)
                .copied()
                .filter(|level| supports_effort(Some(&settings), *level))
        {
            settings.thinking.get_or_insert_default().default_effort = Some(level);
        }
        let api = settings.api.unwrap_or(provider.api);
        let mut rows = Vec::new();
        for level in
            std::iter::once(None).chain(available_efforts(Some(&settings)).into_iter().map(Some))
        {
            if let Some(level) = level {
                settings.thinking.get_or_insert_default().default_effort = Some(level);
            }
            let mut payload = serde_json::json!({});
            api.thinking(&mut payload, &settings);
            let mut field = Vec::new();
            let mut value = &payload;
            while let Some((key, child)) = value.as_object().and_then(|o| o.iter().next()) {
                field.push(key.as_str());
                value = child;
            }
            let (value, detail) = if field.is_empty() {
                ("Omit".to_owned(), "No thinking parameter".to_owned())
            } else {
                (value.to_string(), format!("{} = {value}", field.join(".")))
            };
            rows.push(EffortOption {
                level,
                value,
                detail,
            });
        }
        rows
    }

    /// Enabled models as selector rows for the `/models` picker and the
    /// `/config` subagent model selector, ordered and labelled identically.
    pub(crate) fn model_choices(&self) -> Vec<ModelChoice> {
        self.enabled_models()
            .map(|(key, provider, model, effective)| {
                let id = format!("{key}/{model}");
                let name = trimmed_non_empty(effective.display_name.as_deref())
                    .unwrap_or_else(|| model.to_owned());
                let detail = match provider_unavailable_reason(provider) {
                    Some(reason) => format!("ID  {id} · {reason}"),
                    None => format!("ID  {id}"),
                };
                ModelChoice {
                    name: clean(&name).replace('\n', " "),
                    provider: clean(provider.display(key)).replace('\n', " "),
                    detail,
                    id,
                }
            })
            .collect()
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
        #[cfg(unix)]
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
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    if fs::rename(legacy, preferred).is_ok() {
        #[cfg(unix)]
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            // A hand-written legacy file may be group readable; pin 0600.
            #[cfg(unix)]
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
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(windows)]
        use std::os::windows::fs::OpenOptionsExt;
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
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        // `mode` above is filtered through the umask; pin the exact bits.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}

fn ensure_private_parent(parent: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut cursor = parent;
    while !cursor.exists() {
        missing.push(cursor.to_path_buf());
        let Some(next) = cursor.parent().filter(|p| !p.as_os_str().is_empty()) else {
            break;
        };
        cursor = next;
    }
    if missing.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        #[cfg(unix)]
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| parent.display().to_string())?;
        for dir in missing.into_iter().rev() {
            #[cfg(unix)]
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .with_context(|| dir.display().to_string())?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = missing;
        fs::create_dir_all(parent).with_context(|| parent.display().to_string())?;
    }
    Ok(())
}

fn non_empty_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

// ---------------------------------------------------------------------------
// Wire-format deserialization (strict TOML 1.0 + legacy compatibility)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    default_model: String,
    #[serde(default)]
    subagent_model: Option<String>,
    #[serde(default)]
    subagent_effort: Option<Effort>,
    #[serde(default)]
    model_auto_compact_token_limit: Option<NonZeroU64>,
    #[serde(default)]
    model_auto_compact_threshold_percent: Option<u8>,
    #[serde(default)]
    model_auto_compact_token_limit_scope: AutoCompactScope,
    #[serde(default)]
    model_post_turn_compact_threshold_percent: u8,
    #[serde(default)]
    notifications: Notifications,
    #[serde(default = "default_scroll_lines")]
    scroll_lines: u8,
    #[serde(default = "default_paste_collapse_lines")]
    paste_collapse_lines: u32,
    #[serde(default = "default_command_output_limit_bytes")]
    command_output_limit_bytes: u32,
    #[serde(default = "default_tool_result_limit_bytes")]
    tool_result_limit_bytes: u32,
    #[serde(default = "default_read_max_lines")]
    read_max_lines: u32,
    #[serde(default = "default_read_max_line_bytes")]
    read_max_line_bytes: u32,
    #[serde(default = "default_read_max_output_bytes")]
    read_max_output_bytes: u32,
    #[serde(default = "default_read_max_image_bytes")]
    read_max_image_bytes: u32,
    #[serde(default = "default_request_timeout_secs")]
    request_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    max_retries: u32,
    #[serde(default = "default_memory_enabled")]
    memory_enabled: bool,
    #[serde(default)]
    effort_overrides: BTreeMap<String, Effort>,
    #[serde(default)]
    presets: BTreeMap<String, ModelSettings>,
    #[serde(default)]
    providers: BTreeMap<String, RawProvider>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvider {
    #[serde(default)]
    name: Option<String>,
    api: Api,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    models: Vec<RawModelEntry>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    settings: BTreeMap<String, RawSettingsEntry>,
}

enum RawModelEntry {
    Id(String),
    Inline {
        id: String,
        effort: Option<Effort>,
        settings: Box<ModelSettings>,
        has_extra_keys: bool,
        has_settings_keys: bool,
    },
}

struct RawSettingsEntry {
    effort: Option<Effort>,
    settings: ModelSettings,
    has_settings_keys: bool,
}

/// Filters `id` (for inline model entries) and `effort` out of a TOML map so
/// the remaining entries can delegate directly to `ModelSettings::deserialize`
/// with full `#[serde(deny_unknown_fields)]` diagnostics.
struct FilteredModelMap<A> {
    inner: A,
    allow_id: bool,
    id: Option<String>,
    effort: Option<Effort>,
    has_extra_keys: bool,
    has_settings_keys: bool,
}

impl<'de, A: de::MapAccess<'de>> de::MapAccess<'de> for &mut FilteredModelMap<A> {
    type Error = A::Error;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        while let Some(key) = self.inner.next_key::<String>()? {
            if self.allow_id && key == "id" {
                if self.id.is_some() {
                    return Err(de::Error::duplicate_field("id"));
                }
                self.id = Some(self.inner.next_value()?);
                continue;
            }
            if key == "effort" {
                if self.effort.is_some() {
                    return Err(de::Error::duplicate_field("effort"));
                }
                self.effort = Some(self.inner.next_value()?);
                self.has_extra_keys = true;
                continue;
            }
            self.has_extra_keys = true;
            self.has_settings_keys = true;
            return seed
                .deserialize(de::value::StringDeserializer::<A::Error>::new(key))
                .map(Some);
        }
        Ok(None)
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.inner.next_value_seed(seed)
    }
}

impl<'de> Deserialize<'de> for RawModelEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> de::Visitor<'de> for EntryVisitor {
            type Value = RawModelEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a model id string or an inline model table")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(RawModelEntry::Id(value.to_owned()))
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut filtered = FilteredModelMap {
                    inner: map,
                    allow_id: true,
                    id: None,
                    effort: None,
                    has_extra_keys: false,
                    has_settings_keys: false,
                };
                let settings = ModelSettings::deserialize(de::value::MapAccessDeserializer::new(
                    &mut filtered,
                ))?;
                let id = filtered.id.ok_or_else(|| de::Error::missing_field("id"))?;
                Ok(RawModelEntry::Inline {
                    id,
                    effort: filtered.effort,
                    settings: Box::new(settings),
                    has_extra_keys: filtered.has_extra_keys,
                    has_settings_keys: filtered.has_settings_keys,
                })
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

impl<'de> Deserialize<'de> for RawSettingsEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct SettingsVisitor;

        impl<'de> de::Visitor<'de> for SettingsVisitor {
            type Value = RawSettingsEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a model settings table")
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut filtered = FilteredModelMap {
                    inner: map,
                    allow_id: false,
                    id: None,
                    effort: None,
                    has_extra_keys: false,
                    has_settings_keys: false,
                };
                let settings = ModelSettings::deserialize(de::value::MapAccessDeserializer::new(
                    &mut filtered,
                ))?;
                Ok(RawSettingsEntry {
                    effort: filtered.effort,
                    settings,
                    has_settings_keys: filtered.has_settings_keys,
                })
            }
        }

        deserializer.deserialize_map(SettingsVisitor)
    }
}

fn validate_compact_threshold(percent: Option<u8>, legacy: Option<NonZeroU64>) -> Result<()> {
    if let Some(limit) = legacy {
        ensure!(
            percent.is_none(),
            "Set only one of model_auto_compact_threshold_percent and model_auto_compact_token_limit"
        );
        u64_to_i64(limit.get())?;
    }
    SettingPatch::AutoCompactThresholdPercent(percent).validate()
}

impl TryFrom<RawConfig> for Config {
    type Error = String;

    fn try_from(raw: RawConfig) -> std::result::Result<Self, Self::Error> {
        // Older files may contain a separate post-turn trigger. Only the main threshold applies now.
        if raw.model_post_turn_compact_threshold_percent > 100 {
            return Err(
                "model_post_turn_compact_threshold_percent must be between 0 and 100".into(),
            );
        }
        validate_compact_threshold(
            raw.model_auto_compact_threshold_percent,
            raw.model_auto_compact_token_limit,
        )
        .map_err(|e| e.to_string())?;
        validate_command_output_limit_bytes(raw.command_output_limit_bytes)
            .map_err(|e| e.to_string())?;
        validate_tool_result_limit_bytes(raw.tool_result_limit_bytes).map_err(|e| e.to_string())?;
        validate_read_max_lines(raw.read_max_lines).map_err(|e| e.to_string())?;
        validate_read_max_line_bytes(raw.read_max_line_bytes).map_err(|e| e.to_string())?;
        validate_read_max_output_bytes(raw.read_max_output_bytes).map_err(|e| e.to_string())?;
        validate_read_max_image_bytes(raw.read_max_image_bytes).map_err(|e| e.to_string())?;
        validate_setting_value(SettingId::ScrollLines.spec(), u64::from(raw.scroll_lines))
            .map_err(|e| e.to_string())?;
        validate_setting_value(
            SettingId::RequestTimeoutSecs.spec(),
            raw.request_timeout_secs,
        )
        .map_err(|e| e.to_string())?;
        for (name, preset) in &raw.presets {
            if !valid_provider_key(name) {
                return Err(format!(
                    "preset '{name}' key must be a lowercase slug: letters, digits and dashes without a leading or trailing dash"
                ));
            }
            if preset.preset.is_some() {
                return Err(format!("preset '{name}' must not reference another preset"));
            }
        }

        let mut effort_overrides = raw.effort_overrides;
        let mut providers = BTreeMap::new();

        for (provider_key, raw_provider) in raw.providers {
            let mut models = Vec::with_capacity(raw_provider.models.len());
            let mut settings = BTreeMap::new();

            for entry in raw_provider.models {
                match entry {
                    RawModelEntry::Id(id) => models.push(id),
                    RawModelEntry::Inline {
                        id,
                        effort,
                        settings: inline_settings,
                        has_extra_keys,
                        has_settings_keys,
                    } => {
                        if has_extra_keys && raw_provider.settings.contains_key(&id) {
                            return Err(format!(
                                "provider '{provider_key}' model '{id}' must configure settings either inline in 'models' or in 'settings', not both"
                            ));
                        }
                        if let Some(preset_name) = inline_settings.preset.as_deref()
                            && !raw.presets.contains_key(preset_name)
                        {
                            return Err(format!(
                                "provider '{provider_key}' model '{id}': unknown preset '{preset_name}'"
                            ));
                        }
                        if let Some(level) = effort {
                            let full_id = format!("{provider_key}/{id}");
                            if effort_overrides.contains_key(&full_id) {
                                return Err(format!(
                                    "provider '{provider_key}' model '{id}' sets 'effort' more than once"
                                ));
                            }
                            effort_overrides.insert(full_id, level);
                        }
                        if has_settings_keys {
                            settings.insert(id.clone(), *inline_settings);
                        }
                        models.push(id);
                    }
                }
            }

            let model_set: BTreeSet<&str> = models.iter().map(String::as_str).collect();
            for (model_id, entry) in raw_provider.settings {
                if let Some(preset_name) = entry.settings.preset.as_deref()
                    && !raw.presets.contains_key(preset_name)
                {
                    return Err(format!(
                        "provider '{provider_key}' model '{model_id}': unknown preset '{preset_name}'"
                    ));
                }
                if let Some(level) = entry.effort {
                    let full_id = format!("{provider_key}/{model_id}");
                    if effort_overrides.contains_key(&full_id) {
                        return Err(format!(
                            "provider '{provider_key}' model '{model_id}' sets 'effort' more than once"
                        ));
                    }
                    effort_overrides.insert(full_id, level);
                }
                if entry.has_settings_keys
                    || entry.effort.is_none()
                    || !model_set.contains(model_id.as_str())
                {
                    settings.insert(model_id, entry.settings);
                }
            }

            providers.insert(
                provider_key,
                Provider {
                    name: raw_provider.name,
                    api: raw_provider.api,
                    base_url: raw_provider.base_url,
                    api_key: raw_provider.api_key,
                    api_key_env: raw_provider.api_key_env,
                    models,
                    headers: raw_provider.headers,
                    settings,
                },
            );
        }

        Ok(Config {
            default_model: raw.default_model,
            subagent_model: raw
                .subagent_model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned),
            subagent_effort: raw.subagent_effort,
            model_auto_compact_token_limit: raw.model_auto_compact_token_limit,
            model_auto_compact_threshold_percent: raw.model_auto_compact_threshold_percent,
            model_auto_compact_token_limit_scope: raw.model_auto_compact_token_limit_scope,
            notifications: raw.notifications,
            scroll_lines: raw.scroll_lines,
            paste_collapse_lines: raw.paste_collapse_lines,
            command_output_limit_bytes: raw.command_output_limit_bytes,
            tool_result_limit_bytes: raw.tool_result_limit_bytes,
            read_max_lines: raw.read_max_lines,
            read_max_line_bytes: raw.read_max_line_bytes,
            read_max_output_bytes: raw.read_max_output_bytes,
            read_max_image_bytes: raw.read_max_image_bytes,
            request_timeout_secs: raw.request_timeout_secs,
            max_retries: raw.max_retries,
            memory_enabled: raw.memory_enabled,
            effort_overrides,
            presets: raw.presets,
            providers,
            scratch: ModelSettings::default(),
        })
    }
}

// ---------------------------------------------------------------------------
// Preset merging, emptiness checks, and normalization
// ---------------------------------------------------------------------------

impl Compatibility {
    fn is_empty(&self) -> bool {
        self.max_tokens_field.is_none()
            && self.json_mode.is_none()
            && self.omit_empty_system.is_none()
    }
}

impl Advanced {
    fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.max_retries.is_none()
            && self.request_timeout_secs.is_none()
            && self.headers.is_empty()
            && self.extra_params.is_empty()
            && self
                .compatibility
                .as_ref()
                .is_none_or(Compatibility::is_empty)
    }
}

impl Pricing {
    fn is_empty(&self) -> bool {
        self.input_per_million.is_none()
            && self.output_per_million.is_none()
            && self.cache_read_per_million.is_none()
            && self.cache_write_per_million.is_none()
    }
}

impl Capabilities {
    fn is_empty(&self) -> bool {
        self.tool_calling.is_none()
            && self.parallel_tool_calls.is_none()
            && self.streaming.is_none()
            && self.structured_output.is_none()
            && self.system_message.is_none()
            && self.prompt_caching.is_none()
    }
}

impl Thinking {
    fn is_empty(&self) -> bool {
        self.support.is_none()
            && self.default_effort.is_none()
            && self.efforts.is_none()
            && self.format.is_none()
            && self.budget.is_none()
            && self.mapping.is_empty()
    }
}

impl ModelSettings {
    /// Whether no preset or field is configured on this entry.
    pub fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.display_name.is_none()
            && self.description.is_none()
            && self.enabled.is_none()
            && self.api.is_none()
            && self.max_input_tokens.is_none()
            && self.max_output_tokens.is_none()
            && self.default_output_tokens.is_none()
            && self.context_window.is_none()
            && self.reasoning_effort.is_none()
            && self.input_modalities.is_none()
            && self.output_modalities.is_none()
            && self.thinking.as_ref().is_none_or(Thinking::is_empty)
            && self
                .capabilities
                .as_ref()
                .is_none_or(Capabilities::is_empty)
            && self.pricing.as_ref().is_none_or(Pricing::is_empty)
            && self.advanced.as_ref().is_none_or(Advanced::is_empty)
    }

    /// Overlay `self` onto `base` (a preset): `self` wins for scalars and
    /// vectors, nested structs merge field-by-field, and nested maps merge by
    /// key. The returned value has `preset` cleared.
    pub fn merge_over(&self, base: &Self) -> Self {
        Self {
            preset: None,
            display_name: self
                .display_name
                .clone()
                .or_else(|| base.display_name.clone()),
            description: self
                .description
                .clone()
                .or_else(|| base.description.clone()),
            enabled: self.enabled.or(base.enabled),
            api: self.api.or(base.api),
            max_input_tokens: self.max_input_tokens.or(base.max_input_tokens),
            max_output_tokens: self.max_output_tokens.or(base.max_output_tokens),
            default_output_tokens: self.default_output_tokens.or(base.default_output_tokens),
            context_window: self.context_window.or(base.context_window),
            reasoning_effort: self
                .reasoning_effort
                .clone()
                .or_else(|| base.reasoning_effort.clone()),
            input_modalities: self
                .input_modalities
                .clone()
                .or_else(|| base.input_modalities.clone()),
            output_modalities: self
                .output_modalities
                .clone()
                .or_else(|| base.output_modalities.clone()),
            thinking: match (&base.thinking, &self.thinking) {
                (None, other) | (other, None) => other.clone(),
                (Some(b), Some(c)) => Some(Thinking {
                    support: c.support.or(b.support),
                    default_effort: c.default_effort.or(b.default_effort),
                    efforts: c.efforts.clone().or_else(|| b.efforts.clone()),
                    format: c.format.clone().or_else(|| b.format.clone()),
                    budget: c.budget.or(b.budget),
                    mapping: merge_maps(&b.mapping, &c.mapping),
                }),
            },
            capabilities: match (&base.capabilities, &self.capabilities) {
                (None, other) | (other, None) => other.clone(),
                (Some(b), Some(c)) => Some(Capabilities {
                    tool_calling: c.tool_calling.or(b.tool_calling),
                    parallel_tool_calls: c.parallel_tool_calls.or(b.parallel_tool_calls),
                    streaming: c.streaming.or(b.streaming),
                    structured_output: c.structured_output.or(b.structured_output),
                    system_message: c.system_message.or(b.system_message),
                    prompt_caching: c.prompt_caching.or(b.prompt_caching),
                }),
            },
            pricing: match (&base.pricing, &self.pricing) {
                (None, other) | (other, None) => other.clone(),
                (Some(b), Some(c)) => Some(Pricing {
                    input_per_million: c.input_per_million.or(b.input_per_million),
                    output_per_million: c.output_per_million.or(b.output_per_million),
                    cache_read_per_million: c.cache_read_per_million.or(b.cache_read_per_million),
                    cache_write_per_million: c
                        .cache_write_per_million
                        .or(b.cache_write_per_million),
                }),
            },
            advanced: match (&base.advanced, &self.advanced) {
                (None, other) | (other, None) => other.clone(),
                (Some(b), Some(c)) => Some(Advanced {
                    temperature: c.temperature.or(b.temperature),
                    top_p: c.top_p.or(b.top_p),
                    max_retries: c.max_retries.or(b.max_retries),
                    request_timeout_secs: c.request_timeout_secs.or(b.request_timeout_secs),
                    headers: merge_maps(&b.headers, &c.headers),
                    extra_params: merge_maps(&b.extra_params, &c.extra_params),
                    compatibility: match (&b.compatibility, &c.compatibility) {
                        (None, other) | (other, None) => other.clone(),
                        (Some(bc), Some(cc)) => Some(Compatibility {
                            max_tokens_field: cc.max_tokens_field.or(bc.max_tokens_field),
                            json_mode: cc.json_mode.or(bc.json_mode),
                            omit_empty_system: cc.omit_empty_system.or(bc.omit_empty_system),
                        }),
                    },
                }),
            },
        }
    }
}

fn merge_maps<K: Clone + Ord, V: Clone>(
    base: &BTreeMap<K, V>,
    child: &BTreeMap<K, V>,
) -> BTreeMap<K, V> {
    let mut merged = base.clone();
    merged.extend(child.iter().map(|(k, v)| (k.clone(), v.clone())));
    merged
}

fn prune_default<T: PartialEq>(slot: &mut Option<T>, inherited: Option<&T>, default: &T) {
    if slot.as_ref() == Some(default) && inherited.is_none_or(|value| value == default) {
        *slot = None;
    }
}

fn prune_tristate(slot: &mut Option<Tristate>, inherited: Option<Tristate>) {
    prune_default(slot, inherited.as_ref(), &Tristate::Auto);
}

fn prune_model_settings(settings: &mut ModelSettings, base: Option<&ModelSettings>) {
    prune_default(
        &mut settings.enabled,
        base.and_then(|b| b.enabled.as_ref()),
        &true,
    );
    if let Some(thinking) = settings.thinking.as_mut() {
        let bt = base.and_then(|b| b.thinking.as_ref());
        prune_tristate(&mut thinking.support, bt.and_then(|b| b.support));
        prune_default(
            &mut thinking.format,
            bt.and_then(|b| b.format.as_ref()),
            &RequestFormat::Auto,
        );
        prune_default(
            &mut thinking.budget,
            bt.and_then(|b| b.budget.as_ref()),
            &Budget::Auto,
        );
        if thinking.is_empty() {
            settings.thinking = None;
        }
    }
    if let Some(capabilities) = settings.capabilities.as_mut() {
        let bc = base.and_then(|b| b.capabilities.as_ref());
        // `tool_calling = "auto"` stays unpruned so hand-edited pins are not
        // overwritten by metadata refresh.
        prune_tristate(
            &mut capabilities.parallel_tool_calls,
            bc.and_then(|b| b.parallel_tool_calls),
        );
        prune_tristate(&mut capabilities.streaming, bc.and_then(|b| b.streaming));
        prune_tristate(
            &mut capabilities.structured_output,
            bc.and_then(|b| b.structured_output),
        );
        prune_tristate(
            &mut capabilities.system_message,
            bc.and_then(|b| b.system_message),
        );
        prune_tristate(
            &mut capabilities.prompt_caching,
            bc.and_then(|b| b.prompt_caching),
        );
        if capabilities.is_empty() {
            settings.capabilities = None;
        }
    }
    if settings.pricing.as_ref().is_some_and(Pricing::is_empty) {
        settings.pricing = None;
    }
    if let Some(advanced) = settings.advanced.as_mut() {
        let bcm = base
            .and_then(|b| b.advanced.as_ref())
            .and_then(|a| a.compatibility.as_ref());
        if let Some(compatibility) = advanced.compatibility.as_mut() {
            prune_tristate(
                &mut compatibility.max_tokens_field,
                bcm.and_then(|b| b.max_tokens_field),
            );
            prune_tristate(&mut compatibility.json_mode, bcm.and_then(|b| b.json_mode));
            prune_tristate(
                &mut compatibility.omit_empty_system,
                bcm.and_then(|b| b.omit_empty_system),
            );
            if compatibility.is_empty() {
                advanced.compatibility = None;
            }
        }
        if advanced.is_empty() {
            settings.advanced = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Strict TOML 1.0 emission and in-place patching via `toml_edit`
// ---------------------------------------------------------------------------

const MAX_INLINE_WIDTH: usize = 120;

fn modality_str(modality: Modality) -> &'static str {
    match modality {
        Modality::Text => "text",
        Modality::Image => "image",
        Modality::Audio => "audio",
        Modality::Video => "video",
        Modality::File => "file",
    }
}

fn tristate_str(state: Tristate) -> &'static str {
    match state {
        Tristate::Auto => "auto",
        Tristate::Enabled => "enabled",
        Tristate::Disabled => "disabled",
    }
}

fn u64_to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("integer {value} exceeds TOML i64 range"))
}

/// Format an `f32` using its shortest decimal representation instead of
/// widening to `f64` (which would turn `0.3_f32` into `0.30000001192092896`).
fn f32_to_value(value: f32) -> toml_edit::Value {
    if value.is_finite() {
        let mut repr = value.to_string();
        if !repr.contains(['.', 'e', 'E']) {
            repr.push_str(".0");
        }
        if let Ok(parsed) = repr.parse::<toml_edit::Value>() {
            return parsed;
        }
    }
    toml_edit::Value::from(f64::from(value))
}

fn request_format_value(format: &RequestFormat) -> toml_edit::Value {
    match format {
        RequestFormat::Custom(path) => toml_edit::Value::from(format!("custom:{path}")),
        other => toml_edit::Value::from(other.as_str()),
    }
}

fn budget_value(budget: Budget) -> Result<toml_edit::Value> {
    Ok(match budget {
        Budget::Auto => toml_edit::Value::from("auto"),
        Budget::Fixed(tokens) => toml_edit::Value::from(u64_to_i64(tokens.get())?),
    })
}

fn effort_value_to_toml(value: &EffortValue) -> Result<toml_edit::Value> {
    Ok(match value {
        EffortValue::String(text) => toml_edit::Value::from(text.as_str()),
        EffortValue::Tokens(tokens) => toml_edit::Value::from(u64_to_i64(*tokens)?),
        EffortValue::Bool(flag) => toml_edit::Value::from(*flag),
        EffortValue::Omit => toml_edit::Value::from("omit"),
        EffortValue::Unsupported => toml_edit::Value::from("unsupported"),
    })
}

/// Ordered intermediate TOML representation used to decide cleanly between
/// single-key dotted entries, inline tables, and expanded dotted sub-tables.
enum TomlNode {
    Scalar(toml_edit::Value),
    Array(Vec<TomlNode>),
    Map {
        entries: Vec<(String, TomlNode)>,
        /// Fixed-schema structs collapse a single entry into a dotted key
        /// (`thinking.support = "enabled"`), while free-form dicts keep braces
        /// when short (`advanced.headers = { X-Title = "Nexi Agent" }`).
        dotted_single: bool,
    },
}

impl TomlNode {
    fn from_toml_value(value: &toml::Value) -> Result<Self> {
        Ok(match value {
            toml::Value::String(s) => Self::Scalar(toml_edit::Value::from(s.as_str())),
            toml::Value::Integer(i) => Self::Scalar(toml_edit::Value::from(*i)),
            toml::Value::Float(f) => Self::Scalar(toml_edit::Value::from(*f)),
            toml::Value::Boolean(b) => Self::Scalar(toml_edit::Value::from(*b)),
            toml::Value::Datetime(dt) => Self::Scalar(
                dt.to_string()
                    .parse::<toml_edit::Value>()
                    .with_context(|| format!("invalid TOML datetime {dt}"))?,
            ),
            toml::Value::Array(items) => Self::Array(
                items
                    .iter()
                    .map(Self::from_toml_value)
                    .collect::<Result<Vec<_>>>()?,
            ),
            toml::Value::Table(table) => Self::Map {
                entries: table
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), Self::from_toml_value(v)?)))
                    .collect::<Result<Vec<_>>>()?,
                dotted_single: false,
            },
        })
    }

    fn to_inline_value(&self) -> toml_edit::Value {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::Array(items) => toml_edit::Value::Array(build_inline_array(items)),
            Self::Map { entries, .. } => {
                let mut inline = toml_edit::InlineTable::new();
                for (key, child) in entries {
                    let value = match child {
                        Self::Map {
                            entries: sub,
                            dotted_single: true,
                        } if sub.len() == 1 => {
                            let mut sub_inline = match child.to_inline_value() {
                                toml_edit::Value::InlineTable(table) => table,
                                _ => unreachable!("map converts to inline table"),
                            };
                            sub_inline.set_dotted(true);
                            toml_edit::Value::InlineTable(sub_inline)
                        }
                        _ => child.to_inline_value(),
                    };
                    inline.insert(key, value);
                }
                inline.fmt();
                toml_edit::Value::InlineTable(inline)
            }
        }
    }
}

fn build_inline_array(items: &[TomlNode]) -> toml_edit::Array {
    let mut array = toml_edit::Array::new();
    for item in items {
        array.push_formatted(item.to_inline_value());
    }
    array.fmt();
    array
}

fn build_multiline_array(items: &[TomlNode]) -> toml_edit::Array {
    let mut array = toml_edit::Array::new();
    for item in items {
        let mut value = item.to_inline_value();
        value.decor_mut().set_prefix("\n  ");
        value.decor_mut().set_suffix("");
        array.push_formatted(value);
    }
    array.set_trailing_comma(true);
    array.set_trailing("\n");
    array
}

fn format_key_path(path: &[&str]) -> String {
    path.iter()
        .map(|segment| toml_edit::Key::new(*segment).to_string())
        .collect::<Vec<_>>()
        .join(".")
}

fn insert_dotted_value(table: &mut toml_edit::Table, path: &[&str], value: toml_edit::Value) {
    let mut current = table;
    for segment in &path[..path.len() - 1] {
        let entry = current.entry(segment).or_insert_with(|| {
            let mut sub = toml_edit::Table::new();
            sub.set_dotted(true);
            toml_edit::Item::Table(sub)
        });
        current = entry.as_table_mut().expect("dotted intermediate table");
    }
    current.insert(path[path.len() - 1], toml_edit::Item::Value(value));
}

fn insert_node_into_table(table: &mut toml_edit::Table, path: &[&str], node: &TomlNode) {
    match node {
        TomlNode::Scalar(value) => insert_dotted_value(table, path, value.clone()),
        TomlNode::Array(items) => {
            let inline = build_inline_array(items);
            let width = format_key_path(path).len() + 3 + inline.to_string().len();
            let array = if width <= MAX_INLINE_WIDTH || items.is_empty() {
                inline
            } else {
                build_multiline_array(items)
            };
            insert_dotted_value(table, path, toml_edit::Value::Array(array));
        }
        TomlNode::Map {
            entries,
            dotted_single,
        } => {
            if entries.is_empty() {
                insert_dotted_value(
                    table,
                    path,
                    toml_edit::Value::InlineTable(toml_edit::InlineTable::new()),
                );
                return;
            }
            if *dotted_single && entries.len() == 1 {
                let (key, child) = &entries[0];
                let mut next = path.to_vec();
                next.push(key.as_str());
                insert_node_into_table(table, &next, child);
                return;
            }
            let inline = node.to_inline_value();
            let width = format_key_path(path).len() + 3 + inline.to_string().len();
            if width <= MAX_INLINE_WIDTH {
                insert_dotted_value(table, path, inline);
            } else {
                for (key, child) in entries {
                    let mut next = path.to_vec();
                    next.push(key.as_str());
                    insert_node_into_table(table, &next, child);
                }
            }
        }
    }
}

fn string_array_node(values: impl IntoIterator<Item = &'static str>) -> TomlNode {
    TomlNode::Array(
        values
            .into_iter()
            .map(|value| TomlNode::Scalar(toml_edit::Value::from(value)))
            .collect(),
    )
}

fn settings_entries(settings: &ModelSettings) -> Result<Vec<(String, TomlNode)>> {
    let mut entries = Vec::new();
    let push_str = |entries: &mut Vec<(String, TomlNode)>, key: &str, value: &Option<String>| {
        if let Some(text) = value {
            entries.push((
                key.to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(text.as_str())),
            ));
        }
    };
    let push_nz = |entries: &mut Vec<(String, TomlNode)>,
                   key: &str,
                   value: Option<NonZeroU64>|
     -> Result<()> {
        if let Some(number) = value {
            entries.push((
                key.to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(u64_to_i64(number.get())?)),
            ));
        }
        Ok(())
    };

    push_str(&mut entries, "preset", &settings.preset);
    push_str(&mut entries, "display_name", &settings.display_name);
    push_str(&mut entries, "description", &settings.description);
    if let Some(enabled) = settings.enabled {
        entries.push((
            "enabled".to_owned(),
            TomlNode::Scalar(toml_edit::Value::from(enabled)),
        ));
    }
    if let Some(api) = settings.api {
        entries.push((
            "api".to_owned(),
            TomlNode::Scalar(toml_edit::Value::from(api.as_str())),
        ));
    }
    push_nz(&mut entries, "context_window", settings.context_window)?;
    push_nz(&mut entries, "max_input_tokens", settings.max_input_tokens)?;
    push_nz(
        &mut entries,
        "max_output_tokens",
        settings.max_output_tokens,
    )?;
    push_nz(
        &mut entries,
        "default_output_tokens",
        settings.default_output_tokens,
    )?;
    push_str(&mut entries, "reasoning_effort", &settings.reasoning_effort);
    if let Some(modalities) = &settings.input_modalities {
        entries.push((
            "input_modalities".to_owned(),
            string_array_node(modalities.iter().copied().map(modality_str)),
        ));
    }
    if let Some(modalities) = &settings.output_modalities {
        entries.push((
            "output_modalities".to_owned(),
            string_array_node(modalities.iter().copied().map(modality_str)),
        ));
    }
    if let Some(thinking) = &settings.thinking {
        let mut fields = Vec::new();
        if let Some(support) = thinking.support {
            fields.push((
                "support".to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(tristate_str(support))),
            ));
        }
        if let Some(default_effort) = thinking.default_effort {
            fields.push((
                "default_effort".to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(default_effort.as_str())),
            ));
        }
        if let Some(efforts) = &thinking.efforts {
            fields.push((
                "efforts".to_owned(),
                string_array_node(efforts.iter().copied().map(Effort::as_str)),
            ));
        }
        if let Some(format) = &thinking.format {
            fields.push((
                "format".to_owned(),
                TomlNode::Scalar(request_format_value(format)),
            ));
        }
        if let Some(budget) = thinking.budget {
            fields.push(("budget".to_owned(), TomlNode::Scalar(budget_value(budget)?)));
        }
        if !thinking.mapping.is_empty() {
            let mapping = thinking
                .mapping
                .iter()
                .map(|(effort, value)| {
                    Ok((
                        effort.as_str().to_owned(),
                        TomlNode::Scalar(effort_value_to_toml(value)?),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            fields.push((
                "mapping".to_owned(),
                TomlNode::Map {
                    entries: mapping,
                    dotted_single: false,
                },
            ));
        }
        entries.push((
            "thinking".to_owned(),
            TomlNode::Map {
                entries: fields,
                dotted_single: true,
            },
        ));
    }
    if let Some(capabilities) = &settings.capabilities {
        let mut fields = Vec::new();
        for (key, value) in [
            ("tool_calling", capabilities.tool_calling),
            ("parallel_tool_calls", capabilities.parallel_tool_calls),
            ("streaming", capabilities.streaming),
            ("structured_output", capabilities.structured_output),
            ("system_message", capabilities.system_message),
            ("prompt_caching", capabilities.prompt_caching),
        ] {
            if let Some(state) = value {
                fields.push((
                    key.to_owned(),
                    TomlNode::Scalar(toml_edit::Value::from(tristate_str(state))),
                ));
            }
        }
        entries.push((
            "capabilities".to_owned(),
            TomlNode::Map {
                entries: fields,
                dotted_single: true,
            },
        ));
    }
    if let Some(pricing) = &settings.pricing {
        let mut fields = Vec::new();
        for (key, value) in [
            ("input_per_million", pricing.input_per_million),
            ("output_per_million", pricing.output_per_million),
            ("cache_read_per_million", pricing.cache_read_per_million),
            ("cache_write_per_million", pricing.cache_write_per_million),
        ] {
            if let Some(price) = value {
                fields.push((
                    key.to_owned(),
                    TomlNode::Scalar(toml_edit::Value::from(price)),
                ));
            }
        }
        entries.push((
            "pricing".to_owned(),
            TomlNode::Map {
                entries: fields,
                dotted_single: true,
            },
        ));
    }
    if let Some(advanced) = &settings.advanced {
        let mut fields = Vec::new();
        if let Some(temperature) = advanced.temperature {
            fields.push((
                "temperature".to_owned(),
                TomlNode::Scalar(f32_to_value(temperature)),
            ));
        }
        if let Some(top_p) = advanced.top_p {
            fields.push(("top_p".to_owned(), TomlNode::Scalar(f32_to_value(top_p))));
        }
        if let Some(max_retries) = advanced.max_retries {
            fields.push((
                "max_retries".to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(i64::from(max_retries))),
            ));
        }
        if let Some(timeout) = advanced.request_timeout_secs {
            fields.push((
                "request_timeout_secs".to_owned(),
                TomlNode::Scalar(toml_edit::Value::from(u64_to_i64(timeout)?)),
            ));
        }
        if !advanced.headers.is_empty() {
            fields.push(("headers".to_owned(), headers_node(&advanced.headers)));
        }
        if !advanced.extra_params.is_empty() {
            let params = advanced
                .extra_params
                .iter()
                .map(|(k, v)| Ok((k.clone(), TomlNode::from_toml_value(v)?)))
                .collect::<Result<Vec<_>>>()?;
            fields.push((
                "extra_params".to_owned(),
                TomlNode::Map {
                    entries: params,
                    dotted_single: false,
                },
            ));
        }
        if let Some(compatibility) = &advanced.compatibility {
            let mut compat_fields = Vec::new();
            for (key, value) in [
                ("max_tokens_field", compatibility.max_tokens_field),
                ("json_mode", compatibility.json_mode),
                ("omit_empty_system", compatibility.omit_empty_system),
            ] {
                if let Some(state) = value {
                    compat_fields.push((
                        key.to_owned(),
                        TomlNode::Scalar(toml_edit::Value::from(tristate_str(state))),
                    ));
                }
            }
            fields.push((
                "compatibility".to_owned(),
                TomlNode::Map {
                    entries: compat_fields,
                    dotted_single: true,
                },
            ));
        }
        entries.push((
            "advanced".to_owned(),
            TomlNode::Map {
                entries: fields,
                dotted_single: true,
            },
        ));
    }
    Ok(entries)
}

fn headers_node(headers: &BTreeMap<String, String>) -> TomlNode {
    TomlNode::Map {
        entries: headers
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    TomlNode::Scalar(toml_edit::Value::from(v.as_str())),
                )
            })
            .collect(),
        dotted_single: false,
    }
}

fn build_inline_model(
    model_id: &str,
    settings: Option<&ModelSettings>,
    effort: Option<Effort>,
) -> Result<toml_edit::Value> {
    let mut entries = vec![(
        "id".to_owned(),
        TomlNode::Scalar(toml_edit::Value::from(model_id)),
    )];
    if let Some(settings) = settings {
        entries.extend(settings_entries(settings)?);
    }
    if let Some(level) = effort {
        entries.push((
            "effort".to_owned(),
            TomlNode::Scalar(toml_edit::Value::from(level.as_str())),
        ));
    }
    let node = TomlNode::Map {
        entries,
        dotted_single: false,
    };
    Ok(node.to_inline_value())
}

fn build_settings_table(
    settings: Option<&ModelSettings>,
    effort: Option<Effort>,
) -> Result<toml_edit::Table> {
    let mut table = toml_edit::Table::new();
    if let Some(settings) = settings {
        for (key, node) in settings_entries(settings)? {
            insert_node_into_table(&mut table, &[key.as_str()], &node);
        }
    }
    if let Some(level) = effort {
        table.insert(
            "effort",
            toml_edit::Item::Value(toml_edit::Value::from(level.as_str())),
        );
    }
    Ok(table)
}

fn build_preset_item(name: &str, preset: &ModelSettings) -> Result<(toml_edit::Item, bool)> {
    let node = TomlNode::Map {
        entries: settings_entries(preset)?,
        dotted_single: false,
    };
    let inline = node.to_inline_value();
    let width = toml_edit::Key::new(name).to_string().len() + 3 + inline.to_string().len();
    if width <= MAX_INLINE_WIDTH {
        Ok((toml_edit::Item::Value(inline), true))
    } else {
        Ok((
            toml_edit::Item::Table(build_settings_table(Some(preset), None)?),
            false,
        ))
    }
}

fn build_presets_table(presets: &BTreeMap<String, ModelSettings>) -> Result<toml_edit::Table> {
    let mut table = toml_edit::Table::new();
    let mut has_inline = false;
    let mut expanded = Vec::new();
    for (name, preset) in presets {
        let (item, is_inline) = build_preset_item(name, preset)?;
        if is_inline {
            has_inline = true;
            table.insert(name, item);
        } else {
            expanded.push((name.as_str(), item));
        }
    }
    for (name, item) in expanded {
        table.insert(name, item);
    }
    if !has_inline {
        table.set_implicit(true);
    }
    Ok(table)
}

fn provider_efforts<'a>(config: &'a Config, provider_key: &str) -> BTreeMap<&'a str, Effort> {
    let Some(provider) = config.providers.get(provider_key) else {
        return BTreeMap::new();
    };
    let prefix = format!("{provider_key}/");
    config
        .effort_overrides
        .iter()
        .filter_map(|(id, level)| id.strip_prefix(&prefix).map(|model| (model, *level)))
        .filter(|(model, _)| provider.models.iter().any(|entry| entry == model))
        .collect()
}

fn format_models_array(values: Vec<toml_edit::Value>, has_inline: bool) -> toml_edit::Array {
    if !has_inline {
        let mut single = toml_edit::Array::new();
        for value in &values {
            single.push_formatted(value.clone());
        }
        single.fmt();
        if "models = ".len() + single.to_string().len() <= MAX_INLINE_WIDTH || values.is_empty() {
            return single;
        }
    }
    let mut array = toml_edit::Array::new();
    for mut value in values {
        value.decor_mut().set_prefix("\n  ");
        value.decor_mut().set_suffix("");
        array.push_formatted(value);
    }
    array.set_trailing_comma(true);
    array.set_trailing("\n");
    array
}

fn build_models_and_settings<'a>(
    provider: &'a Provider,
    efforts: &BTreeMap<&'a str, Effort>,
) -> Result<(toml_edit::Array, Option<toml_edit::Table>)> {
    let mut slots = Vec::with_capacity(provider.models.len());
    let mut has_inline = false;
    let mut expanded: Vec<(&str, Option<&ModelSettings>, Option<Effort>)> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();

    for model_id in &provider.models {
        seen.insert(model_id.as_str());
        let settings = provider.settings.get(model_id);
        let effort = efforts.get(model_id.as_str()).copied();
        if settings.is_none() && effort.is_none() {
            slots.push(toml_edit::Value::from(model_id.as_str()));
            continue;
        }
        let inline = build_inline_model(model_id, settings, effort)?;
        // 2-space indent + inline table + trailing comma.
        if inline.to_string().len() + 3 <= MAX_INLINE_WIDTH {
            has_inline = true;
            slots.push(inline);
        } else {
            slots.push(toml_edit::Value::from(model_id.as_str()));
            expanded.push((model_id.as_str(), settings, effort));
        }
    }
    // Preserve any unregistered settings entries on unvalidated saves so callers
    // still see them on reload instead of silently dropping them.
    for (model_id, settings) in &provider.settings {
        if !seen.contains(model_id.as_str()) {
            expanded.push((model_id.as_str(), Some(settings), None));
        }
    }

    let array = format_models_array(slots, has_inline);
    let settings_table = if expanded.is_empty() {
        None
    } else {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        for (model_id, settings, effort) in expanded {
            table.insert(
                model_id,
                toml_edit::Item::Table(build_settings_table(settings, effort)?),
            );
        }
        Some(table)
    };
    Ok((array, settings_table))
}

fn build_provider_table(
    provider: &Provider,
    efforts: &BTreeMap<&str, Effort>,
) -> Result<toml_edit::Table> {
    let mut table = toml_edit::Table::new();
    if let Some(name) = &provider.name {
        table.insert(
            "name",
            toml_edit::Item::Value(toml_edit::Value::from(name.as_str())),
        );
    }
    table.insert(
        "api",
        toml_edit::Item::Value(toml_edit::Value::from(provider.api.as_str())),
    );
    table.insert(
        "base_url",
        toml_edit::Item::Value(toml_edit::Value::from(provider.base_url.as_str())),
    );
    if let Some(api_key) = &provider.api_key {
        table.insert(
            "api_key",
            toml_edit::Item::Value(toml_edit::Value::from(api_key.as_str())),
        );
    }
    if let Some(api_key_env) = &provider.api_key_env {
        table.insert(
            "api_key_env",
            toml_edit::Item::Value(toml_edit::Value::from(api_key_env.as_str())),
        );
    }
    let (models_array, settings_table) = build_models_and_settings(provider, efforts)?;
    table.insert(
        "models",
        toml_edit::Item::Value(toml_edit::Value::Array(models_array)),
    );
    if !provider.headers.is_empty() {
        insert_node_into_table(&mut table, &["headers"], &headers_node(&provider.headers));
    }
    if let Some(settings) = settings_table {
        table.insert("settings", toml_edit::Item::Table(settings));
    }
    Ok(table)
}

fn set_value_preserving_decor(slot: &mut toml_edit::Item, mut next: toml_edit::Value) {
    if let Some(previous) = slot.as_value() {
        *next.decor_mut() = previous.decor().clone();
    }
    *slot = toml_edit::Item::Value(next);
}

fn set_string_preserving_decor(slot: &mut toml_edit::Item, value: &str) {
    set_value_preserving_decor(slot, toml_edit::Value::from(value));
}

fn patch_optional_str(
    table: &mut toml_edit::Table,
    key: &str,
    old: &Option<String>,
    new: &Option<String>,
) {
    if old == new {
        return;
    }
    match new {
        Some(value) => {
            set_string_preserving_decor(table.entry(key).or_insert(toml_edit::Item::None), value)
        }
        None => {
            table.remove(key);
        }
    }
}

fn update_table_implicit(table: &mut toml_edit::Table) {
    let has_direct_values = table.iter().any(|(_, item)| {
        item.is_value()
            || item.is_inline_table()
            || item.as_table().is_some_and(toml_edit::Table::is_dotted)
    });
    table.set_implicit(!has_direct_values);
}

fn legacy_effort_keys_in_doc(doc: &toml_edit::DocumentMut) -> BTreeSet<String> {
    doc.get("effort_overrides")
        .and_then(toml_edit::Item::as_table_like)
        .map(|table| table.iter().map(|(k, _)| k.to_owned()).collect())
        .unwrap_or_default()
}

fn min_table_position(table: &toml_edit::Table) -> Option<isize> {
    let mut best: Option<isize> = None;
    for (_, item) in table.iter() {
        if let Some(sub) = item.as_table() {
            if !sub.is_implicit()
                && !sub.is_dotted()
                && let Some(pos) = sub.position()
            {
                best = Some(best.map_or(pos, |cur| cur.min(pos)));
            }
            if let Some(nested) = min_table_position(sub) {
                best = Some(best.map_or(nested, |cur| cur.min(nested)));
            }
        }
    }
    best
}

fn patch_presets(
    doc: &mut toml_edit::DocumentMut,
    old: &BTreeMap<String, ModelSettings>,
    new: &BTreeMap<String, ModelSettings>,
) -> Result<()> {
    if old == new {
        return Ok(());
    }
    if new.is_empty() {
        doc.remove("presets");
        return Ok(());
    }
    let can_patch = doc.get("presets").is_some_and(toml_edit::Item::is_table);
    if !can_patch {
        let mut table = build_presets_table(new)?;
        if let Some(providers_pos) = doc
            .get("providers")
            .and_then(toml_edit::Item::as_table)
            .and_then(min_table_position)
        {
            table.set_position(Some(providers_pos.saturating_sub(1)));
        }
        doc.insert("presets", toml_edit::Item::Table(table));
        return Ok(());
    }
    let table = doc
        .get_mut("presets")
        .and_then(toml_edit::Item::as_table_mut)
        .expect("checked table above");
    for name in old.keys() {
        if !new.contains_key(name) {
            table.remove(name);
        }
    }
    for (name, preset) in new {
        if old.get(name) == Some(preset) {
            continue;
        }
        table.remove(name);
        let (item, _) = build_preset_item(name, preset)?;
        table.insert(name, item);
    }
    update_table_implicit(table);
    Ok(())
}

impl Config {
    fn patch_compaction(&self, doc: &mut toml_edit::DocumentMut, old: &Self) -> Result<()> {
        if self.model_auto_compact_threshold_percent != old.model_auto_compact_threshold_percent {
            self.setting_value(SettingId::AutoCompactThresholdPercent)
                .apply(doc)?;
        }
        if self.model_auto_compact_token_limit != old.model_auto_compact_token_limit {
            let key = "model_auto_compact_token_limit";
            if let Some(limit) = self.model_auto_compact_token_limit {
                set_value_preserving_decor(&mut doc[key], u64_to_i64(limit.get())?.into());
            } else {
                doc.remove(key);
            }
        }
        if self.model_auto_compact_token_limit_scope != old.model_auto_compact_token_limit_scope {
            set_string_preserving_decor(
                &mut doc[SettingId::AutoCompactScope.spec().key],
                self.model_auto_compact_token_limit_scope.as_str(),
            );
        }
        Ok(())
    }

    fn patch_global_settings(&self, doc: &mut toml_edit::DocumentMut, old: &Self) -> Result<()> {
        for spec in SETTINGS {
            if matches!(
                spec.id,
                SettingId::AutoCompactThresholdPercent
                    | SettingId::AutoCompactScope
                    | SettingId::SessionMemory
            ) {
                continue;
            }
            let current = self.setting_value(spec.id);
            if current != old.setting_value(spec.id) {
                current.apply(doc)?;
            }
        }
        Ok(())
    }

    fn to_document(&self) -> Result<toml_edit::DocumentMut> {
        let mut doc = toml_edit::DocumentMut::new();
        doc.insert(
            "default_model",
            toml_edit::Item::Value(toml_edit::Value::from(self.default_model.as_str())),
        );
        let defaults = Self::default();
        self.patch_compaction(&mut doc, &defaults)?;
        self.patch_global_settings(&mut doc, &defaults)?;
        if !self.presets.is_empty() {
            doc.insert(
                "presets",
                toml_edit::Item::Table(build_presets_table(&self.presets)?),
            );
        }
        if !self.providers.is_empty() {
            let mut providers = toml_edit::Table::new();
            providers.set_implicit(true);
            for (provider_key, provider) in &self.providers {
                let efforts = provider_efforts(self, provider_key);
                providers.insert(
                    provider_key,
                    toml_edit::Item::Table(build_provider_table(provider, &efforts)?),
                );
            }
            doc.insert("providers", toml_edit::Item::Table(providers));
        }
        Ok(doc)
    }

    fn patch_document(&self, doc: &mut toml_edit::DocumentMut, old: &Self) -> Result<()> {
        if old.default_model != self.default_model {
            set_string_preserving_decor(&mut doc["default_model"], &self.default_model);
        }
        self.patch_compaction(doc, old)?;
        self.patch_global_settings(doc, old)?;
        patch_presets(doc, &old.presets, &self.presets)?;

        let legacy_efforts = legacy_effort_keys_in_doc(doc);
        let mut migrated_efforts: BTreeSet<String> = BTreeSet::new();

        if self.providers.is_empty() {
            // Only drop the table when this configuration removed the providers
            // it had; an empty baseline must not erase concurrent additions.
            if !old.providers.is_empty() {
                doc.remove("providers");
            }
        } else {
            let any_provider_changed = old.providers != self.providers
                || self
                    .providers
                    .keys()
                    .any(|key| provider_efforts(old, key) != provider_efforts(self, key));
            let providers_is_table = doc.get("providers").is_some_and(toml_edit::Item::is_table);
            if any_provider_changed || providers_is_table {
                if !providers_is_table {
                    let mut providers = toml_edit::Table::new();
                    providers.set_implicit(true);
                    doc.insert("providers", toml_edit::Item::Table(providers));
                }
                let providers_table = doc
                    .get_mut("providers")
                    .and_then(toml_edit::Item::as_table_mut)
                    .expect("checked table above");

                for key in old.providers.keys() {
                    if !self.providers.contains_key(key) {
                        providers_table.remove(key);
                    }
                }

                for (provider_key, provider) in &self.providers {
                    let old_efforts = provider_efforts(old, provider_key);
                    let new_efforts = provider_efforts(self, provider_key);
                    let old_provider = old.providers.get(provider_key);
                    if providers_table.contains_key(provider_key)
                        && old_provider == Some(provider)
                        && old_efforts == new_efforts
                    {
                        continue;
                    }
                    let can_patch = old_provider.is_some()
                        && providers_table
                            .get(provider_key)
                            .is_some_and(|item| item.as_table().is_some_and(|t| !t.is_dotted()));
                    if let (Some(old_provider), true) = (old_provider, can_patch) {
                        let ptable = providers_table
                            .get_mut(provider_key)
                            .and_then(toml_edit::Item::as_table_mut)
                            .expect("checked table above");
                        patch_optional_str(ptable, "name", &old_provider.name, &provider.name);
                        if old_provider.api != provider.api {
                            set_string_preserving_decor(
                                ptable.entry("api").or_insert(toml_edit::Item::None),
                                provider.api.as_str(),
                            );
                        }
                        if old_provider.base_url != provider.base_url {
                            set_string_preserving_decor(
                                ptable.entry("base_url").or_insert(toml_edit::Item::None),
                                &provider.base_url,
                            );
                        }
                        patch_optional_str(
                            ptable,
                            "api_key",
                            &old_provider.api_key,
                            &provider.api_key,
                        );
                        patch_optional_str(
                            ptable,
                            "api_key_env",
                            &old_provider.api_key_env,
                            &provider.api_key_env,
                        );
                        if old_provider.headers != provider.headers {
                            ptable.remove("headers");
                            if !provider.headers.is_empty() {
                                insert_node_into_table(
                                    ptable,
                                    &["headers"],
                                    &headers_node(&provider.headers),
                                );
                            }
                        }
                        if old_provider.models != provider.models
                            || old_provider.settings != provider.settings
                            || old_efforts != new_efforts
                        {
                            let mut old_settings = ptable
                                .remove("settings")
                                .and_then(|item| item.into_table().ok())
                                .unwrap_or_else(|| {
                                    let mut t = toml_edit::Table::new();
                                    t.set_implicit(true);
                                    t
                                });
                            let mut slots = Vec::with_capacity(provider.models.len());
                            let mut has_inline = false;
                            let mut new_settings_table = toml_edit::Table::new();
                            new_settings_table.set_implicit(true);
                            let mut seen: BTreeSet<&str> = BTreeSet::new();

                            for model_id in &provider.models {
                                seen.insert(model_id.as_str());
                                let full_id = format!("{provider_key}/{model_id}");
                                let settings = provider.settings.get(model_id);
                                let effort = new_efforts.get(model_id.as_str()).copied();
                                let unchanged_model = old_provider.settings.get(model_id)
                                    == settings
                                    && old_efforts.get(model_id.as_str()).copied() == effort
                                    && !legacy_efforts.contains(&full_id);
                                if unchanged_model
                                    && settings.is_some()
                                    && let Some(existing_entry) = old_settings.remove(model_id)
                                {
                                    slots.push(toml_edit::Value::from(model_id.as_str()));
                                    new_settings_table.insert(model_id, existing_entry);
                                    continue;
                                }
                                if settings.is_none() && effort.is_none() {
                                    slots.push(toml_edit::Value::from(model_id.as_str()));
                                    continue;
                                }
                                let inline = build_inline_model(model_id, settings, effort)?;
                                if inline.to_string().len() + 3 <= MAX_INLINE_WIDTH {
                                    has_inline = true;
                                    slots.push(inline);
                                } else {
                                    slots.push(toml_edit::Value::from(model_id.as_str()));
                                    new_settings_table.insert(
                                        model_id,
                                        toml_edit::Item::Table(build_settings_table(
                                            settings, effort,
                                        )?),
                                    );
                                }
                                if effort.is_some() {
                                    migrated_efforts.insert(full_id);
                                }
                            }
                            for (model_id, settings) in &provider.settings {
                                if !seen.contains(model_id.as_str()) {
                                    new_settings_table.insert(
                                        model_id,
                                        toml_edit::Item::Table(build_settings_table(
                                            Some(settings),
                                            None,
                                        )?),
                                    );
                                }
                            }
                            ptable.insert(
                                "models",
                                toml_edit::Item::Value(toml_edit::Value::Array(
                                    format_models_array(slots, has_inline),
                                )),
                            );
                            if !new_settings_table.is_empty() {
                                update_table_implicit(&mut new_settings_table);
                                ptable
                                    .insert("settings", toml_edit::Item::Table(new_settings_table));
                            }
                        }
                    } else {
                        let old_meta = providers_table
                            .remove(provider_key)
                            .and_then(|item| item.into_table().ok())
                            .map(|t| (t.decor().clone(), t.position()));
                        let mut table = build_provider_table(provider, &new_efforts)?;
                        if let Some((decor, position)) = old_meta {
                            if decor
                                .prefix()
                                .and_then(toml_edit::RawString::as_str)
                                .is_some_and(|s| s.contains('#'))
                            {
                                *table.decor_mut() = decor;
                            }
                            if let Some(pos) = position {
                                table.set_position(Some(pos));
                            }
                        }
                        providers_table.insert(provider_key, toml_edit::Item::Table(table));
                        for model_id in new_efforts.keys() {
                            migrated_efforts.insert(format!("{provider_key}/{model_id}"));
                        }
                    }
                }
                update_table_implicit(providers_table);
            }
        }

        // Remove migrated, deleted, or orphan keys from legacy `[effort_overrides]`,
        // leaving still-active keys for untouched providers intact.
        if let Some(item) = doc.get_mut("effort_overrides")
            && let Some(table) = item.as_table_like_mut()
        {
            let to_remove: Vec<String> = table
                .iter()
                .map(|(k, _)| k.to_owned())
                .filter(|key| {
                    migrated_efforts.contains(key)
                        || !self.effort_overrides.contains_key(key)
                        || key.split_once('/').is_none_or(|(pid, mid)| {
                            !self
                                .providers
                                .get(pid)
                                .is_some_and(|p| p.models.iter().any(|m| m == mid))
                        })
                })
                .collect();
            for key in to_remove {
                table.remove(&key);
            }
            if table.is_empty() {
                doc.remove("effort_overrides");
            }
        }
        Ok(())
    }
}

fn remove_legacy_effort_key(doc: &mut toml_edit::DocumentMut, id: &str) {
    let empty = if let Some(table) = doc
        .get_mut("effort_overrides")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        table.remove(id);
        table.is_empty()
    } else {
        false
    };
    if empty {
        doc.remove("effort_overrides");
    }
}

fn expand_array_multiline(array: &mut toml_edit::Array) {
    for value in array.iter_mut() {
        let prefix = value
            .decor()
            .prefix()
            .and_then(toml_edit::RawString::as_str)
            .unwrap_or("");
        let next_prefix = if prefix.contains('#') {
            format!("{}\n  ", prefix.trim_end())
        } else {
            "\n  ".to_owned()
        };
        value.decor_mut().set_prefix(next_prefix);
    }
    array.set_trailing_comma(true);
    let trailing = array.trailing().as_str().unwrap_or("");
    if !trailing.contains('\n') {
        if trailing.contains('#') {
            array.set_trailing(format!("{trailing}\n"));
        } else {
            array.set_trailing("\n");
        }
    }
}

fn maybe_collapse_bare_array(array: &mut toml_edit::Array) {
    if array.is_empty() {
        array.set_trailing_comma(false);
        array.set_trailing("");
        return;
    }
    let has_inline_or_comment = array.iter().any(|value| {
        value.as_str().is_none()
            || value
                .decor()
                .prefix()
                .and_then(toml_edit::RawString::as_str)
                .is_some_and(|s| s.contains('#'))
            || value
                .decor()
                .suffix()
                .and_then(toml_edit::RawString::as_str)
                .is_some_and(|s| s.contains('#'))
    }) || array.trailing().as_str().is_some_and(|s| s.contains('#'));
    if has_inline_or_comment {
        return;
    }
    let mut single = toml_edit::Array::new();
    for value in array.iter() {
        if let Some(text) = value.as_str() {
            single.push(text);
        }
    }
    single.fmt();
    if "models = ".len() + single.to_string().len() <= MAX_INLINE_WIDTH {
        let outer = array.decor().clone();
        *array = single;
        *array.decor_mut() = outer;
    }
}

fn normalize_inline_table_decor(inline: &mut toml_edit::InlineTable) {
    fn clear_nested_dotted_suffix(table: &mut toml_edit::InlineTable) {
        let is_dotted = table.is_dotted();
        for (_, value) in table.iter_mut() {
            if let Some(sub) = value.as_inline_table_mut()
                && sub.is_dotted()
            {
                clear_nested_dotted_suffix(sub);
            } else if is_dotted
                && value
                    .decor()
                    .suffix()
                    .and_then(toml_edit::RawString::as_str)
                    .is_some_and(|s| s.chars().all(char::is_whitespace))
            {
                value.decor_mut().set_suffix("");
            }
        }
    }
    let outer = inline.decor().clone();
    clear_nested_dotted_suffix(inline);
    inline.fmt();
    if inline.iter().last().is_some_and(|(_, v)| {
        v.as_inline_table()
            .is_some_and(toml_edit::InlineTable::is_dotted)
    }) && !inline.to_string().ends_with(" }")
    {
        inline.set_trailing(" ");
    }
    *inline.decor_mut() = outer;
}

fn patch_model_effort(
    provider_table: &mut dyn toml_edit::TableLike,
    full_id: &str,
    model_id: &str,
    target: Option<Effort>,
) -> Result<()> {
    let has_settings_entry = provider_table
        .get("settings")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|settings| settings.get(model_id))
        .and_then(toml_edit::Item::as_table_like)
        .is_some();

    if has_settings_entry {
        let mut remove_settings_table = false;
        if let Some(settings_item) = provider_table.get_mut("settings") {
            let mut remove_model_entry = false;
            if let Some(settings_like) = settings_item.as_table_like_mut() {
                if let Some(model_item) = settings_like.get_mut(model_id) {
                    match target {
                        Some(level) => {
                            if let Some(table) = model_item.as_table_mut()
                                && !table.is_dotted()
                            {
                                table.set_implicit(false);
                            }
                            let mut inserted = false;
                            if let Some(model_like) = model_item.as_table_like_mut() {
                                if let Some(existing) = model_like.get_mut("effort") {
                                    set_string_preserving_decor(existing, level.as_str());
                                } else {
                                    model_like.insert(
                                        "effort",
                                        toml_edit::Item::Value(toml_edit::Value::from(
                                            level.as_str(),
                                        )),
                                    );
                                    inserted = true;
                                }
                            }
                            if inserted && let Some(inline) = model_item.as_inline_table_mut() {
                                normalize_inline_table_decor(inline);
                            }
                        }
                        None => {
                            if let Some(model_like) = model_item.as_table_like_mut() {
                                model_like.remove("effort");
                            }
                            if let Some(table) = model_item.as_table_mut() {
                                if table.is_empty() && table.iter().next().is_none() {
                                    remove_model_entry = true;
                                } else if !table.is_dotted() {
                                    update_table_implicit(table);
                                }
                            } else if let Some(inline) = model_item.as_inline_table_mut() {
                                if inline.is_empty() {
                                    remove_model_entry = true;
                                } else {
                                    normalize_inline_table_decor(inline);
                                }
                            }
                        }
                    }
                }
                if remove_model_entry {
                    settings_like.remove(model_id);
                }
            }
            if let Some(settings_table) = settings_item.as_table_mut() {
                if settings_table.is_empty() && settings_table.iter().next().is_none() {
                    remove_settings_table = true;
                } else if !settings_table.is_dotted() {
                    update_table_implicit(settings_table);
                }
            } else if let Some(inline) = settings_item.as_inline_table()
                && inline.is_empty()
            {
                remove_settings_table = true;
            }
        }
        if remove_settings_table {
            provider_table.remove("settings");
        }
        return Ok(());
    }

    let Some(models_array) = provider_table
        .get_mut("models")
        .and_then(toml_edit::Item::as_array_mut)
    else {
        if target.is_some() {
            bail!("Unregistered model: {full_id}");
        }
        return Ok(());
    };

    let index = models_array.iter().position(|value| {
        value.as_str() == Some(model_id)
            || value
                .as_inline_table()
                .and_then(|table| table.get("id"))
                .and_then(toml_edit::Value::as_str)
                == Some(model_id)
    });
    let Some(index) = index else {
        if target.is_some() {
            bail!("Unregistered model: {full_id}");
        }
        return Ok(());
    };

    match target {
        Some(level) => {
            if let Some(inline) = models_array
                .get_mut(index)
                .and_then(|v| v.as_inline_table_mut())
            {
                if let Some(existing) = inline.get_mut("effort") {
                    let mut next = toml_edit::Value::from(level.as_str());
                    *next.decor_mut() = existing.decor().clone();
                    *existing = next;
                } else {
                    inline.insert("effort", toml_edit::Value::from(level.as_str()));
                    normalize_inline_table_decor(inline);
                }
            } else {
                let outer = models_array
                    .get(index)
                    .map(|v| v.decor().clone())
                    .unwrap_or_default();
                let mut inline = toml_edit::InlineTable::new();
                inline.insert("id", toml_edit::Value::from(model_id));
                inline.insert("effort", toml_edit::Value::from(level.as_str()));
                inline.fmt();
                *inline.decor_mut() = outer;
                models_array.replace(index, toml_edit::Value::InlineTable(inline));
                let is_multiline = models_array
                    .trailing()
                    .as_str()
                    .unwrap_or("")
                    .contains('\n')
                    || models_array.iter().any(|v| {
                        v.decor()
                            .prefix()
                            .and_then(toml_edit::RawString::as_str)
                            .is_some_and(|s| s.contains('\n'))
                    });
                if !is_multiline {
                    expand_array_multiline(models_array);
                }
            }
        }
        None => {
            let collapse_to_string = if let Some(inline) = models_array
                .get_mut(index)
                .and_then(|v| v.as_inline_table_mut())
            {
                inline.remove("effort");
                if inline.len() == 1 && inline.contains_key("id") {
                    true
                } else {
                    normalize_inline_table_decor(inline);
                    false
                }
            } else {
                false
            };
            if collapse_to_string {
                let outer = models_array
                    .get(index)
                    .map(|v| v.decor().clone())
                    .unwrap_or_default();
                let mut text = toml_edit::Value::from(model_id);
                *text.decor_mut() = outer;
                models_array.replace(index, text);
                maybe_collapse_bare_array(models_array);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "config/schema_tests.rs"]
mod schema_tests;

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
    fn auto_compact_limit_uses_global_override_and_window_cap() {
        let mut config = Config::default();
        assert_eq!(config.auto_compact_limit(None), 96_000);
        assert_eq!(config.auto_compact_limit(Some(1_003)), 752);
        config.model_auto_compact_token_limit = NonZeroU64::new(900);
        assert_eq!(config.auto_compact_limit(Some(1_000)), 900);
        assert_eq!(config.auto_compact_limit(Some(503)), 477);
        assert_eq!(config.auto_compact_limit(None), 900);
        assert_eq!(config.auto_compact_limit(Some(u64::MAX)), 900);
    }

    #[test]
    fn one_percentage_replaces_legacy_triggers_and_tracks_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "model_auto_compact_token_limit = 325000\nmodel_post_turn_compact_threshold_percent = 65\n# other settings\n").unwrap();
        let legacy = Config::load(&path).unwrap().unwrap();
        assert_eq!(legacy.auto_compact_limit(Some(200_000)), 190_000);
        let id = SettingId::AutoCompactThresholdPercent;
        assert!(!legacy.setting_is_default(id));
        let updated = Config::save_setting(&path, id.parse_input("85%").unwrap()).unwrap();
        assert_eq!(updated.auto_compact_limit(Some(200_000)), 170_000);
        assert_eq!(updated.auto_compact_limit(None), 108_800);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("model_auto_compact_threshold_percent = 85"));
        assert!(text.contains("# other settings"));
        assert!(!text.contains("model_auto_compact_token_limit"));
        assert!(!text.contains("model_post_turn"));
    }

    #[test]
    fn global_compaction_round_trips_and_patches_without_model_settings() {
        let mut config = valid_config();
        config.model_auto_compact_token_limit = NonZeroU64::new(40_000);
        config.model_auto_compact_token_limit_scope = AutoCompactScope::BodyAfterPrefix;
        assert_eq!(
            toml::from_str::<Config>(&toml_text(&config)).unwrap(),
            config
        );
        assert!(config.with_efforts().providers["p"].settings.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().unwrap(), config);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#"model_auto_compact_token_limit_scope = "body_after_prefix""#));
        fs::write(&path, text.replace("40000", "40000 # custom limit")).unwrap();
        config.model_auto_compact_token_limit = NonZeroU64::new(30_000);
        config.save(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("30000 # custom limit")
        );
        let defaults = valid_config();
        defaults.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().unwrap(), defaults);
    }

    #[test]
    fn compaction_settings_are_global_only_and_validated() {
        for invalid in [
            "model_auto_compact_token_limit = 0",
            "model_auto_compact_threshold_percent = 0",
            "model_auto_compact_threshold_percent = 96",
            "model_auto_compact_threshold_percent = 85\nmodel_auto_compact_token_limit = 1000",
            "model_post_turn_compact_threshold_percent = 101",
            r#"model_auto_compact_token_limit_scope = "unknown""#,
            "[presets.example]\nmodel_auto_compact_token_limit = 100",
            r#"[providers.p]
api = "responses"
base_url = "https://example.com"
models = [{ id = "m", model_auto_compact_token_limit = 100 }]"#,
        ] {
            assert!(toml::from_str::<Config>(invalid).is_err(), "{invalid}");
        }
        let config = Config {
            model_auto_compact_threshold_percent: Some(96),
            ..Config::default()
        };
        assert!(config.validate().is_err());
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
        let settings = config
            .effective_model_settings("openai", "gpt-4.1-mini")
            .unwrap();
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
            #[cfg(unix)]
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
        assert!(
            text.contains("default_model = \"demo/lab/b\" # active"),
            "{text}"
        );
        assert!(text.contains("effort = \"high\""), "{text}");
        assert!(text.contains("high = 8192 # custom budget"), "{text}");
        assert!(!text.contains("[effort_overrides]"), "{text}");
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
        let cleared_text = fs::read_to_string(&path).unwrap();
        assert!(
            cleared_text.contains("[providers.demo.settings.\"lab/b\".thinking]"),
            "{cleared_text}"
        );
        assert!(
            cleared_text.contains("high = 8192 # custom budget"),
            "{cleared_text}"
        );
        assert!(
            !cleared_text
                .lines()
                .any(|line| line.trim_start().starts_with("effort =")),
            "{cleared_text}"
        );
        assert!(
            !cleared_text.contains("[providers.demo.settings.\"lab/b\"]\n"),
            "{cleared_text}"
        );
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
            #[cfg(unix)]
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
            preset: None,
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
                .effective_model_settings("openai", "gpt-4.1-mini")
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
        let base = std::env::temp_dir().join("xdg/config");
        let mut expected = base.clone();
        expected.extend(suffix);
        assert_eq!(resolve_config_path(Some(base.as_os_str()), home), expected);

        // A trailing slash is normalised away by `join`.
        assert_eq!(
            resolve_config_path(Some(base.join("").as_os_str()), home),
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

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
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
        #[cfg(unix)]
        assert_eq!(mode_of(&preferred), 0o600, "the file stays private");
        #[cfg(unix)]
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

    const LEGACY_RIKSA_TOML: &str = r#"default_model = "riksa/meta/muse-ember-1.1"

[effort_overrides]
"riksa/meta/muse-ember-1.1" = "high"
"riksa/openai/gpt-6.1-terra" = "low"
"riksa/openai/gpt-6.3-astra" = "medium"

[providers.riksa]
name = "Riksa"
api = "responses"
base_url = "https://riksa-router.nexifle.com/v1"
api_key = "xxxxxxxxxxxxxxxxxxxxxxxxxxx"
models = ["deepseek-ai/deepseek-v4.1-flash-1017", "meta/muse-ember-1.1", "openai/gpt-6.3-astra", "openai/gpt-6.2-sol", "openai/gpt-6.1-terra"]

[providers.riksa.settings."deepseek-ai/deepseek-v4.1-flash-1017"]
input_modalities = ["text", "image"]

[providers.riksa.settings."deepseek-ai/deepseek-v4.1-flash-1017".thinking]
support = "enabled"
budget = "auto"

[providers.riksa.settings."meta/muse-ember-1.1"]
max_output_tokens = 128000
context_window = 200000

[providers.riksa.settings."meta/muse-ember-1.1".thinking]
support = "enabled"
default_effort = "high"
format = "auto"

[providers.riksa.settings."openai/gpt-6.1-terra"]
max_output_tokens = 128000
context_window = 200000
input_modalities = ["text", "image"]

[providers.riksa.settings."openai/gpt-6.2-sol"]
max_output_tokens = 128000
context_window = 200000
input_modalities = ["text", "image"]

[providers.riksa.settings."openai/gpt-6.3-astra"]
max_output_tokens = 128000
context_window = 200000
input_modalities = ["text", "image"]
"#;

    #[test]
    fn riksa_legacy_config_migrates_with_preset_to_exact_layout() {
        let mut config: Config = toml::from_str(LEGACY_RIKSA_TOML).unwrap();
        config.presets.insert(
            "gpt-6".into(),
            ModelSettings {
                context_window: NonZeroU64::new(200_000),
                max_output_tokens: NonZeroU64::new(128_000),
                input_modalities: Some(vec![Modality::Text, Modality::Image]),
                ..ModelSettings::default()
            },
        );
        for model in [
            "openai/gpt-6.1-terra",
            "openai/gpt-6.2-sol",
            "openai/gpt-6.3-astra",
        ] {
            let entry = config.model_settings_mut("riksa", model);
            entry.preset = Some("gpt-6".into());
            entry.context_window = None;
            entry.max_output_tokens = None;
            entry.input_modalities = None;
        }
        config.normalize();
        config.validate().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        #[cfg(unix)]
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let rendered = fs::read_to_string(&path).unwrap();
        let expected = r#"default_model = "riksa/meta/muse-ember-1.1"

[presets]
gpt-6 = { context_window = 200000, max_output_tokens = 128000, input_modalities = ["text", "image"] }

[providers.riksa]
name = "Riksa"
api = "responses"
base_url = "https://riksa-router.nexifle.com/v1"
api_key = "xxxxxxxxxxxxxxxxxxxxxxxxxxx"
models = [
  { id = "deepseek-ai/deepseek-v4.1-flash-1017", input_modalities = ["text", "image"], thinking.support = "enabled" },
  "meta/muse-ember-1.1",
  { id = "openai/gpt-6.3-astra", preset = "gpt-6", effort = "medium" },
  { id = "openai/gpt-6.2-sol", preset = "gpt-6" },
  { id = "openai/gpt-6.1-terra", preset = "gpt-6", effort = "low" },
]

[providers.riksa.settings."meta/muse-ember-1.1"]
context_window = 200000
max_output_tokens = 128000
thinking = { support = "enabled", default_effort = "high" }
effort = "high"
"#;
        assert_eq!(rendered, expected);

        let reloaded = Config::load(&path).unwrap().unwrap();
        assert_eq!(reloaded, config);

        let runtime = reloaded.with_efforts();
        let deepseek = runtime
            .model_settings("riksa", "deepseek-ai/deepseek-v4.1-flash-1017")
            .unwrap();
        assert_eq!(deepseek.context_window, None);
        assert_eq!(deepseek.max_output_tokens, None);
        assert_eq!(
            deepseek.input_modalities,
            Some(vec![Modality::Text, Modality::Image])
        );
        assert_eq!(
            deepseek.thinking.as_ref().unwrap().support,
            Some(Tristate::Enabled)
        );
        assert_eq!(deepseek.thinking.as_ref().unwrap().budget, None);

        let meta = runtime
            .model_settings("riksa", "meta/muse-ember-1.1")
            .unwrap();
        assert_eq!(meta.context_window, NonZeroU64::new(200_000));
        assert_eq!(meta.max_output_tokens, NonZeroU64::new(128_000));
        assert_eq!(meta.input_modalities, None);
        assert_eq!(
            meta.thinking.as_ref().unwrap().default_effort,
            Some(Effort::High)
        );
        assert_eq!(meta.thinking.as_ref().unwrap().format, None);

        for (model, expected_effort) in [
            ("openai/gpt-6.3-astra", Some(Effort::Medium)),
            ("openai/gpt-6.2-sol", None),
            ("openai/gpt-6.1-terra", Some(Effort::Low)),
        ] {
            let entry = runtime.model_settings("riksa", model).unwrap();
            assert_eq!(entry.preset, None);
            assert_eq!(entry.context_window, NonZeroU64::new(200_000));
            assert_eq!(entry.max_output_tokens, NonZeroU64::new(128_000));
            assert_eq!(
                entry.input_modalities,
                Some(vec![Modality::Text, Modality::Image])
            );
            assert_eq!(
                entry.thinking.as_ref().and_then(|t| t.default_effort),
                expected_effort
            );
        }
        assert_eq!(
            reloaded.providers["riksa"].models,
            vec![
                "deepseek-ai/deepseek-v4.1-flash-1017",
                "meta/muse-ember-1.1",
                "openai/gpt-6.3-astra",
                "openai/gpt-6.2-sol",
                "openai/gpt-6.1-terra",
            ]
        );
    }

    #[test]
    fn riksa_legacy_config_migrates_without_preset() {
        let mut config: Config = toml::from_str(LEGACY_RIKSA_TOML).unwrap();
        config.normalize();
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.toml");
        config.save(&fresh_path).unwrap();
        let fresh = fs::read_to_string(&fresh_path).unwrap();
        assert!(!fresh.contains("[effort_overrides]"), "{fresh}");
        assert!(!fresh.contains("budget = \"auto\""), "{fresh}");
        assert!(!fresh.contains("format = \"auto\""), "{fresh}");
        for line in fresh.lines() {
            assert!(
                line.len() <= MAX_INLINE_WIDTH,
                "line too long ({}): {line}",
                line.len()
            );
        }
        // Expanded settings tables follow `provider.models` order (6.3 before 6.1).
        let pos_63 = fresh
            .find("[providers.riksa.settings.\"openai/gpt-6.3-astra\"]")
            .unwrap();
        let pos_62 = fresh
            .find("[providers.riksa.settings.\"openai/gpt-6.2-sol\"]")
            .unwrap();
        let pos_61 = fresh
            .find("[providers.riksa.settings.\"openai/gpt-6.1-terra\"]")
            .unwrap();
        assert!(pos_63 < pos_62 && pos_62 < pos_61, "{fresh}");
        assert_eq!(Config::load(&fresh_path).unwrap(), Some(config.clone()));

        // Rewriting over the existing legacy file preserves active efforts and removes `[effort_overrides]`.
        let legacy_path = dir.path().join("legacy.toml");
        fs::write(&legacy_path, LEGACY_RIKSA_TOML).unwrap();
        config.save(&legacy_path).unwrap();
        let patched = fs::read_to_string(&legacy_path).unwrap();
        assert!(!patched.contains("[effort_overrides]"), "{patched}");
        assert_eq!(Config::load(&legacy_path).unwrap(), Some(config));
    }

    #[test]
    fn complex_config_renders_inline_and_dotted_subtables_within_width() {
        let mut config: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        config.presets.insert(
            "gpt-4-1-mini".into(),
            ModelSettings {
                display_name: Some("GPT-4.1 mini".into()),
                context_window: NonZeroU64::new(1_047_576),
                ..ModelSettings::default()
            },
        );
        for provider in ["openai", "openai-chat"] {
            let entry = config.model_settings_mut(provider, "gpt-4.1-mini");
            entry.preset = Some("gpt-4-1-mini".into());
            entry.display_name = None;
            entry.context_window = None;
        }
        // Add a reasoning model with mapping, overflow extra_params, and dotted key.
        config
            .providers
            .get_mut("openai")
            .unwrap()
            .models
            .push("o3-example".into());
        *config.model_settings_mut("openai", "o3-example") = ModelSettings {
            thinking: Some(Thinking {
                support: Some(Tristate::Enabled),
                default_effort: Some(Effort::Medium),
                efforts: Some(vec![
                    Effort::Minimal,
                    Effort::Low,
                    Effort::Medium,
                    Effort::High,
                ]),
                format: Some(RequestFormat::ThinkingBudget),
                budget: Some(Budget::Fixed(NonZeroU64::new(4096).unwrap())),
                mapping: BTreeMap::from([
                    (Effort::Low, EffortValue::String("low".into())),
                    (Effort::Medium, EffortValue::Tokens(4096)),
                    (Effort::High, EffortValue::Omit),
                    (Effort::XHigh, EffortValue::Unsupported),
                ]),
            }),
            advanced: Some(Advanced {
                extra_params: BTreeMap::from([
                    ("verbosity".into(), toml::Value::String("low".into())),
                    ("seed".into(), toml::Value::Integer(7)),
                    (
                        "prompt_cache_key".into(),
                        toml::Value::String("nexi-v1".into()),
                    ),
                    (
                        "prompt_cache_retention".into(),
                        toml::Value::String("in-memory".into()),
                    ),
                    ("foo.bar".into(), toml::Value::Integer(1)),
                ]),
                compatibility: Some(Compatibility {
                    max_tokens_field: Some(Tristate::Enabled),
                    json_mode: Some(Tristate::Auto),
                    omit_empty_system: Some(Tristate::Disabled),
                }),
                ..Advanced::default()
            }),
            ..ModelSettings::default()
        };
        config.normalize();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for expected in [
            "temperature = 0.7",
            "top_p = 1.0",
            "advanced.headers = { X-Title = \"Nexi Agent\" }",
            "capabilities = { structured_output = \"enabled\", system_message = \"enabled\" }",
            "pricing = { input_per_million = 0.4, output_per_million = 1.6 }",
            "thinking.mapping = { low = \"low\", medium = 4096, high = \"omit\", xhigh = \"unsupported\" }",
            "advanced.extra_params.\"foo.bar\" = 1",
            "advanced.compatibility = { max_tokens_field = \"enabled\", omit_empty_system = \"disabled\" }",
            "{ id = \"gpt-4.1-mini\", preset = \"gpt-4-1-mini\" },",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        for line in text.lines() {
            assert!(line.len() <= MAX_INLINE_WIDTH, "too long: {line}");
        }
        assert_eq!(Config::load(&path).unwrap(), Some(config));
    }

    #[test]
    fn preset_validation_merging_and_normalization_rules() {
        // Invalid preset slug rejected on parse.
        let bad_slug = "[presets.Bad]\ncontext_window = 100\n";
        assert!(
            toml::from_str::<Config>(bad_slug)
                .unwrap_err()
                .to_string()
                .contains("lowercase slug")
        );
        // Chained preset rejected on parse.
        let chained = "[presets]\na = { context_window = 100 }\nb = { preset = \"a\" }\n";
        assert!(
            toml::from_str::<Config>(chained)
                .unwrap_err()
                .to_string()
                .contains("must not reference another preset")
        );
        // `effort` inside preset rejected.
        let preset_effort = "[presets]\na = { effort = \"high\" }\n";
        assert!(
            toml::from_str::<Config>(preset_effort)
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );
        // Unknown preset reference rejected on parse.
        let unknown_preset = "[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", preset = \"nope\" }]\n";
        assert!(
            toml::from_str::<Config>(unknown_preset)
                .unwrap_err()
                .to_string()
                .contains("unknown preset 'nope'")
        );
        // Unknown field inside inline model gives exact diagnostic.
        let unknown_inline = "[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", bogus = 1 }]\n";
        assert!(
            toml::from_str::<Config>(unknown_inline)
                .unwrap_err()
                .to_string()
                .contains("unknown field `bogus`")
        );
        // Missing `id` inside inline model rejected.
        let missing_id = "[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{ context_window = 100 }]\n";
        assert!(
            toml::from_str::<Config>(missing_id)
                .unwrap_err()
                .to_string()
                .contains("missing field `id`")
        );
        // Any inline key besides `id` alongside `settings.<id>` rejected.
        for extra in ["effort = \"high\"", "preset = \"a\"", "context_window = 10"] {
            let doc = format!(
                "[presets]\na = {{ context_window = 100 }}\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{{ id = \"m\", {extra} }}]\n[providers.p.settings.m]\ndescription = \"hi\"\n"
            );
            assert!(
                toml::from_str::<Config>(&doc)
                    .unwrap_err()
                    .to_string()
                    .contains("not both"),
                "{extra}"
            );
        }
        // Duplicate effort (even same value) rejected.
        let dup_inline = "[effort_overrides]\n\"p/m\" = \"high\"\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", effort = \"high\" }]\n";
        assert!(
            toml::from_str::<Config>(dup_inline)
                .unwrap_err()
                .to_string()
                .contains("more than once")
        );
        let dup_settings = "[effort_overrides]\n\"p/m\" = \"high\"\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [\"m\"]\n[providers.p.settings.m]\neffort = \"high\"\n";
        assert!(
            toml::from_str::<Config>(dup_settings)
                .unwrap_err()
                .to_string()
                .contains("more than once")
        );

        // Merged validation catches preset/model contradiction, unused valid preset ok, unused invalid rejected.
        let mut cfg: Config = toml::from_str(
            "[presets]\nbase = { context_window = 1000, enabled = false, thinking = { support = \"disabled\", budget = 4096 } }\nunused-ok = { context_window = 500 }\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [{ id = \"m\", preset = \"base\", enabled = true, thinking = { support = \"auto\", budget = \"auto\" }, capabilities = { tool_calling = \"auto\", streaming = \"auto\" } }, { id = \"only-effort\", effort = \"low\" }]\n",
        )
        .unwrap();
        // Model with only `effort` has no `Provider.settings` entry.
        assert!(cfg.model_settings("p", "only-effort").is_none());
        assert_eq!(
            cfg.effort_overrides.get("p/only-effort"),
            Some(&Effort::Low)
        );
        // `with_efforts` expands preset before checking `supports_effort`.
        cfg.effort_overrides.insert("p/m".into(), Effort::High);
        let runtime = cfg.with_efforts();
        assert_eq!(
            runtime
                .model_settings("p", "m")
                .unwrap()
                .thinking
                .as_ref()
                .unwrap()
                .default_effort,
            Some(Effort::High)
        );
        // Now test preset `support = "disabled"` suppressing override on a model without inline override.
        cfg.providers
            .get_mut("p")
            .unwrap()
            .models
            .push("no-think".into());
        cfg.model_settings_mut("p", "no-think").preset = Some("base".into());
        cfg.effort_overrides
            .insert("p/no-think".into(), Effort::High);
        let runtime = cfg.with_efforts();
        assert_eq!(
            runtime
                .model_settings("p", "no-think")
                .unwrap()
                .thinking
                .as_ref()
                .unwrap()
                .default_effort,
            None
        );

        // Normalize preserves `enabled = true`, `support = "auto"`, `budget = "auto"` when overriding non-default preset,
        // keeps `tool_calling = "auto"`, prunes `streaming = "auto"`, and removes orphan efforts.
        cfg.effort_overrides.insert("ghost/x".into(), Effort::Max);
        cfg.normalize();
        let m = cfg.model_settings("p", "m").unwrap();
        assert_eq!(m.enabled, Some(true));
        assert_eq!(m.thinking.as_ref().unwrap().support, Some(Tristate::Auto));
        assert_eq!(m.thinking.as_ref().unwrap().budget, Some(Budget::Auto));
        assert_eq!(
            m.capabilities.as_ref().unwrap().tool_calling,
            Some(Tristate::Auto)
        );
        assert_eq!(m.capabilities.as_ref().unwrap().streaming, None);
        assert!(!cfg.effort_overrides.contains_key("ghost/x"));

        // `PartialEq` compares presets.
        let mut other = cfg.clone();
        other.presets.get_mut("unused-ok").unwrap().context_window = NonZeroU64::new(600);
        assert_ne!(cfg, other);

        // Merged token limit contradiction.
        cfg.model_settings_mut("p", "m").max_output_tokens = NonZeroU64::new(2000);
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("must not exceed")
        );
        cfg.model_settings_mut("p", "m").max_output_tokens = None;

        // Unused invalid preset rejected by `validate`.
        cfg.presets.insert(
            "bad-temp".into(),
            ModelSettings {
                advanced: Some(Advanced {
                    temperature: Some(5.0),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
        );
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("preset 'bad-temp': temperature")
        );

        // `remove_model` also removes `effort_overrides`.
        cfg.remove_model("p", "only-effort");
        assert!(!cfg.effort_overrides.contains_key("p/only-effort"));

        // `preset_settings` and `model_label` reflect the referenced preset.
        cfg.presets.get_mut("base").unwrap().display_name = Some("Base Label".into());
        assert_eq!(
            cfg.preset_settings("p", "no-think")
                .and_then(|p| p.display_name.as_deref()),
            Some("Base Label")
        );
        assert_eq!(cfg.model_label("p", "no-think"), "Base Label");
        assert!(cfg.preset_settings("p", "ghost").is_none());

        // Large preset (> 120 chars) expands to `[presets.<name>]` alongside inline presets.
        let mut big = Config::default();
        big.presets.insert(
            "small".into(),
            ModelSettings {
                context_window: NonZeroU64::new(128_000),
                ..ModelSettings::default()
            },
        );
        big.presets.insert(
            "large".into(),
            ModelSettings {
                display_name: Some("Very Long Preset Display Name".into()),
                description: Some(
                    "A preset that exceeds the 120-character single-line threshold".into(),
                ),
                context_window: NonZeroU64::new(200_000),
                max_output_tokens: NonZeroU64::new(128_000),
                ..ModelSettings::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.toml");
        big.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[presets]\nsmall = { context_window = 128000 }"),
            "{text}"
        );
        assert!(text.contains("[presets.large]\n"), "{text}");
        assert_eq!(Config::load(&path).unwrap(), Some(big));

        // Preset-only large config sets `[presets]` implicit (no empty `[presets]` header).
        let mut only_big = Config::default();
        only_big.presets.insert(
            "large".into(),
            ModelSettings {
                description: Some("x".repeat(120)),
                ..ModelSettings::default()
            },
        );
        let path2 = dir.path().join("presets2.toml");
        only_big.save(&path2).unwrap();
        let text2 = fs::read_to_string(&path2).unwrap();
        assert!(!text2.contains("[presets]\n"), "{text2}");
        assert!(text2.contains("[presets.large]\n"), "{text2}");
        assert_eq!(Config::load(&path2).unwrap(), Some(only_big));
    }

    #[test]
    fn save_choice_promotes_and_demotes_bare_and_inline_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let initial = "default_model = \"p/a\"\n\n[effort_overrides]\n\"p/a\" = \"low\"\n\"p/b\" = \"medium\"\n\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [\"a\", \"b\"]\n";
        fs::write(&path, initial).unwrap();

        let mut cfg = Config::load(&path).unwrap().unwrap();
        cfg.effort_overrides.insert("p/a".into(), Effort::High);
        cfg.save_choice(&path, Some("p/a")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("{ id = \"a\", effort = \"high\" },"),
            "{text}"
        );
        assert!(!text.contains("\"p/a\" ="), "{text}");
        // Unrelated legacy entry stays untouched.
        assert!(text.contains("\"p/b\" = \"medium\""), "{text}");

        // Clear `p/a` collapses back to single-line array.
        cfg.effort_overrides.remove("p/a");
        cfg.save_choice(&path, Some("p/a")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("models = [\"a\", \"b\"]"), "{text}");
        assert!(text.contains("\"p/b\" = \"medium\""), "{text}");

        // Clear `p/b` removes legacy entry and drops empty `[effort_overrides]`.
        cfg.effort_overrides.remove("p/b");
        cfg.save_choice(&path, Some("p/b")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[effort_overrides]"), "{text}");

        // Inline table with `preset` and dotted `thinking.support` preserves both on toggle.
        let inline_doc = "default_model = \"p/a\"\n\n[presets]\nbase = { context_window = 1000 }\n\n[providers.p]\napi = \"responses\"\nbase_url = \"https://x\"\nmodels = [\n  { id = \"a\", preset = \"base\", thinking.support = \"enabled\" },\n  \"b\",\n]\n\n[providers.p.settings.b]\neffort = \"low\"\n";
        fs::write(&path, inline_doc).unwrap();
        let mut cfg = Config::load(&path).unwrap().unwrap();
        // `b` had only `effort` in `settings.b`, so `model_settings` is `None`.
        assert!(cfg.model_settings("p", "b").is_none());
        cfg.effort_overrides.insert("p/a".into(), Effort::High);
        cfg.save_choice(&path, Some("p/a")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("{ id = \"a\", preset = \"base\", thinking.support = \"enabled\", effort = \"high\" },"),
            "{text}"
        );
        // Clear `p/a` keeps `preset` and `thinking.support`.
        cfg.effort_overrides.remove("p/a");
        cfg.save_choice(&path, Some("p/a")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("{ id = \"a\", preset = \"base\", thinking.support = \"enabled\" },"),
            "{text}"
        );
        // Clear `p/b` removes empty `settings.b` and `settings`.
        cfg.effort_overrides.remove("p/b");
        cfg.save_choice(&path, Some("p/b")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("settings"), "{text}");
    }

    #[test]
    fn save_preserves_comments_and_untouched_legacy_effort_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let initial = r#"default_model = "a/m1" # primary

[effort_overrides]
"a/m1" = "low"
"b/m2" = "high"
"ghost/old" = "max"

[providers.a]
api = "responses"
base_url = "https://a.example/v1"
models = ["m1"]

[providers.a.settings.m1.thinking]
support = "enabled"

# Keep provider B intact!
[providers.b]
name = "Beta" # inline comment
api = "chat-completions"
base_url = "https://b.example/v1"
models = ["m2"]
"#;
        fs::write(&path, initial).unwrap();
        let mut cfg = Config::load(&path).unwrap().unwrap();
        // Change provider A's model effort; leave B untouched.
        cfg.effort_overrides.insert("a/m1".into(), Effort::Medium);
        cfg.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# primary"), "{text}");
        assert!(text.contains("# Keep provider B intact!"), "{text}");
        assert!(text.contains("name = \"Beta\" # inline comment"), "{text}");
        // Provider A migrated inline; orphan dropped; untouched B's legacy effort preserved!
        assert!(!text.contains("\"a/m1\" ="), "{text}");
        assert!(!text.contains("\"ghost/old\" ="), "{text}");
        assert!(text.contains("\"b/m2\" = \"high\""), "{text}");
        assert!(
            text.contains("{ id = \"m1\", thinking.support = \"enabled\", effort = \"medium\" }"),
            "{text}"
        );
        let reloaded = Config::load(&path).unwrap().unwrap();
        assert_eq!(reloaded.effort_overrides.get("a/m1"), Some(&Effort::Medium));
        assert_eq!(reloaded.effort_overrides.get("b/m2"), Some(&Effort::High));
        assert!(!reloaded.effort_overrides.contains_key("ghost/old"));

        // Editing only provider B's name does not drop B's legacy effort either.
        let mut cfg2 = reloaded;
        cfg2.providers.get_mut("b").unwrap().name = Some("Beta 2".into());
        cfg2.save(&path).unwrap();
        let reloaded2 = Config::load(&path).unwrap().unwrap();
        assert_eq!(reloaded2.providers["b"].name.as_deref(), Some("Beta 2"));
        assert_eq!(reloaded2.effort_overrides.get("b/m2"), Some(&Effort::High));
    }

    #[test]
    fn save_preserves_all_providers_when_providers_is_an_inline_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let initial = r#"default_model = "a/m1"
providers = { a = { api = "chat-completions", base_url = "http://127.0.0.1:9/v1", models = ["m1"] }, b = { api = "chat-completions", base_url = "http://127.0.0.1:9/v1", models = ["m2"] } }

[effort_overrides]
"a/m1" = "low"
"ghost/x" = "max"
"#;
        // 1. Changing only `default_model` preserves the inline `providers` table and `a/m1` legacy effort.
        fs::write(&path, initial).unwrap();
        let mut cfg = Config::load(&path).unwrap().unwrap();
        cfg.default_model = "b/m2".into();
        cfg.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("providers = {"), "{text}");
        assert!(text.contains("\"a/m1\" = \"low\""), "{text}");
        assert!(!text.contains("\"ghost/x\""), "{text}");
        let reloaded = Config::load(&path).unwrap().unwrap();
        assert!(reloaded.providers.contains_key("a"));
        assert!(reloaded.providers.contains_key("b"));
        assert_eq!(reloaded.default_model, "b/m2");
        assert_eq!(reloaded.effort_overrides.get("a/m1"), Some(&Effort::Low));
        reloaded.validate().unwrap();

        // 2. Editing provider `b` re-emits unchanged provider `a` (no data loss) and migrates `a/m1` inline.
        fs::write(&path, initial).unwrap();
        let mut cfg = Config::load(&path).unwrap().unwrap();
        cfg.providers.get_mut("b").unwrap().name = Some("Beta".into());
        cfg.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[effort_overrides]"), "{text}");
        assert!(text.contains("[providers.a]"), "{text}");
        assert!(text.contains("[providers.b]"), "{text}");
        let reloaded = Config::load(&path).unwrap().unwrap();
        assert_eq!(reloaded.default_model, "a/m1");
        assert!(reloaded.providers.contains_key("a"));
        assert_eq!(reloaded.providers["b"].name.as_deref(), Some("Beta"));
        assert_eq!(reloaded.effort_overrides.get("a/m1"), Some(&Effort::Low));
        assert!(!reloaded.effort_overrides.contains_key("ghost/x"));
        reloaded.validate().unwrap();
    }

    #[test]
    fn save_choice_keeps_clean_spacing_on_inline_settings_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let initial = "default_model = \"demo/m1\"\n\n[providers.demo]\napi = \"responses\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodels = [\"m1\"]\n\n[providers.demo.settings]\nm1 = { thinking.support = \"enabled\" }\n";
        fs::write(&path, initial).unwrap();

        let mut cfg = Config::load(&path).unwrap().unwrap();
        cfg.effort_overrides.insert("demo/m1".into(), Effort::High);
        cfg.save_choice(&path, Some("demo/m1")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("m1 = { thinking.support = \"enabled\", effort = \"high\" }\n"),
            "{text}"
        );

        cfg.effort_overrides.remove("demo/m1");
        cfg.save_choice(&path, Some("demo/m1")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("m1 = { thinking.support = \"enabled\" }\n"),
            "{text}"
        );
    }

    #[test]
    fn settings_registry_is_exhaustive_unique_and_round_trips() {
        const ALL: [SettingId; 11] = [
            SettingId::AutoCompactThresholdPercent,
            SettingId::AutoCompactScope,
            SettingId::ScrollLines,
            SettingId::PasteCollapseLines,
            SettingId::Notifications,
            SettingId::RequestTimeoutSecs,
            SettingId::MaxRetries,
            SettingId::SubagentModel,
            SettingId::SubagentEffort,
            SettingId::MemoryEnabled,
            SettingId::SessionMemory,
        ];
        // Compile-time guard: fails if a SettingId variant is added without updating ALL.
        for id in ALL {
            match id {
                SettingId::AutoCompactThresholdPercent
                | SettingId::AutoCompactScope
                | SettingId::ScrollLines
                | SettingId::PasteCollapseLines
                | SettingId::Notifications
                | SettingId::RequestTimeoutSecs
                | SettingId::MaxRetries
                | SettingId::SubagentModel
                | SettingId::SubagentEffort
                | SettingId::MemoryEnabled
                | SettingId::SessionMemory => {}
            }
        }
        assert_eq!(SETTINGS.len(), ALL.len());
        let mut seen_ids = BTreeSet::new();
        let mut seen_keys = BTreeSet::new();
        let section_rank = |section: SettingSection| match section {
            SettingSection::Compaction => 0u8,
            SettingSection::Interface => 1,
            SettingSection::Requests => 2,
            SettingSection::Subagents => 3,
            SettingSection::Memory => 4,
        };
        let mut prev_rank = 0u8;
        for spec in SETTINGS {
            assert!(seen_ids.insert(spec.id), "duplicate id {:?}", spec.id);
            assert!(seen_keys.insert(spec.key), "duplicate key {}", spec.key);
            assert_eq!(spec.id.spec(), spec);
            assert!(!spec.label.is_empty());
            assert!(!spec.description.is_empty());
            assert!(!spec.input_hint.is_empty());
            assert!(!spec.default_display.is_empty());
            assert!(!spec.section.title().is_empty());
            match spec.kind {
                SettingKind::Enum(options) => {
                    assert!(spec.placeholder.is_empty());
                    for option in options {
                        assert!(!option.value.is_empty());
                        assert!(!option.label.is_empty());
                        assert!(!option.description.is_empty());
                        assert!(!option.description.contains("95%"));
                    }
                }
                _ => assert!(
                    !spec.placeholder.is_empty(),
                    "missing placeholder for {}",
                    spec.key
                ),
            }
            assert!(!spec.description.contains("95%"));
            let rank = section_rank(spec.section);
            assert!(rank >= prev_rank, "sections out of order at {}", spec.key);
            prev_rank = rank;
        }
        let default_ctx = SettingContext::default();
        for id in ALL {
            assert!(seen_ids.contains(&id), "missing id {id:?} from SETTINGS");
            assert!(Config::default().setting_is_default(id));
            assert_eq!(Config::default().format_setting_input(id), "");
            assert!(
                !Config::default()
                    .setting_detail_note(id, default_ctx)
                    .contains("95%")
            );
        }

        let cases = [
            (
                SettingId::AutoCompactThresholdPercent,
                "85%",
                "85%",
                "85",
                true,
            ),
            (
                SettingId::AutoCompactScope,
                "body_after_prefix",
                "After initial input",
                "body_after_prefix",
                true,
            ),
            (SettingId::ScrollLines, "12", "12 lines", "12", false),
            (SettingId::PasteCollapseLines, "0", "off", "0", false),
            (SettingId::RequestTimeoutSecs, "45s", "45s", "45", true),
            (SettingId::MaxRetries, "0", "off", "0", true),
        ];
        // Model and effort rows are picked from the shared selector: they reject
        // typed input, so the selector tests cover them instead.
        for spec in SETTINGS {
            if matches!(spec.kind, SettingKind::Model | SettingKind::Effort) {
                assert!(
                    spec.id
                        .parse_input("demo/m1")
                        .unwrap_err()
                        .contains("Press Enter to choose"),
                    "{} must not accept typed input",
                    spec.key
                );
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (id, raw, expected_display, expected_input, affects_client) in cases {
            let patch = id.parse_input(raw).unwrap();
            assert_eq!(patch.id(), id);
            assert_eq!(patch.affects_client(), affects_client);
            let saved = Config::save_setting(&path, patch).unwrap();
            let loaded = Config::load(&path).unwrap().unwrap();
            assert_eq!(saved, loaded);
            assert_eq!(loaded.format_setting_for(id, default_ctx), expected_display);
            assert_eq!(loaded.format_setting_input(id), expected_input);
            assert!(!loaded.setting_is_default(id));
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains(id.spec().key), "missing key in:\n{text}");

            let reset = id.parse_input("   ").unwrap();
            let restored = Config::save_setting(&path, reset).unwrap();
            assert!(restored.setting_is_default(id));
            let text_after = fs::read_to_string(&path).unwrap();
            assert!(
                !text_after.contains(id.spec().key),
                "expected {} removed from:\n{text_after}",
                id.spec().key
            );
        }
        assert_eq!(Config::load(&path).unwrap().unwrap(), Config::default());
        assert_eq!(
            Config::default()
                .format_setting_for(SettingId::AutoCompactThresholdPercent, default_ctx),
            "75%"
        );
        assert_eq!(
            Config::default().format_setting_for(
                SettingId::AutoCompactThresholdPercent,
                SettingContext {
                    context_window: Some(200_000),
                    session_memory: None,
                }
            ),
            "75%"
        );
        assert_eq!(
            Config::default().format_setting_for(SettingId::AutoCompactScope, default_ctx),
            "Full request"
        );
        assert_eq!(
            Config::default().format_setting_for(SettingId::ScrollLines, default_ctx),
            "3 lines"
        );
        assert_eq!(
            Config::default().format_setting_for(SettingId::PasteCollapseLines, default_ctx),
            "30 lines"
        );
        assert_eq!(
            Config::default().format_setting_for(SettingId::RequestTimeoutSecs, default_ctx),
            "120s"
        );
        assert_eq!(
            Config::default().format_setting_for(SettingId::MaxRetries, default_ctx),
            "3 retries"
        );
        let singular = Config {
            scroll_lines: 1,
            paste_collapse_lines: 1,
            request_timeout_secs: 1,
            max_retries: 1,
            ..Config::default()
        };
        assert_eq!(
            singular.format_setting_for(SettingId::ScrollLines, default_ctx),
            "1 line"
        );
        assert_eq!(
            singular.format_setting_for(SettingId::PasteCollapseLines, default_ctx),
            "1 line"
        );
        assert_eq!(
            singular.format_setting_for(SettingId::RequestTimeoutSecs, default_ctx),
            "1s"
        );
        assert_eq!(
            singular.format_setting_for(SettingId::MaxRetries, default_ctx),
            "1 retry"
        );
    }

    #[test]
    fn new_global_settings_defaults_parse_and_validate() {
        let defaults = Config::default();
        assert_eq!(defaults.scroll_lines, DEFAULT_SCROLL_LINES);
        assert_eq!(defaults.paste_collapse_lines, DEFAULT_PASTE_COLLAPSE_LINES);
        assert_eq!(defaults.request_timeout_secs, DEFAULT_REQUEST_TIMEOUT_SECS);
        assert_eq!(defaults.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(defaults.subagent_model, None);
        defaults.validate().unwrap();

        let empty: Config = toml::from_str("").unwrap();
        assert_eq!(empty, defaults);

        let parsed: Config = toml::from_str(&format!(
            "scroll_lines = 100\npaste_collapse_lines = 0\nrequest_timeout_secs = {}\nmax_retries = 0\n",
            i64::MAX
        ))
        .unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.scroll_lines, 100);
        assert_eq!(parsed.paste_collapse_lines, 0);
        assert_eq!(parsed.request_timeout_secs, i64::MAX as u64);
        assert_eq!(parsed.max_retries, 0);

        let with_subagent: Config =
            toml::from_str("subagent_model = \" openai/gpt-4.1 \"\n").unwrap();
        assert_eq!(
            with_subagent.subagent_model.as_deref(),
            Some("openai/gpt-4.1")
        );
        // An unregistered or disabled model is valid configuration and falls back
        // to inheriting at spawn time.
        with_subagent.validate().unwrap();
        let blank_subagent: Config = toml::from_str("subagent_model = \"  \"\n").unwrap();
        assert_eq!(blank_subagent.subagent_model, None);

        let min_bounds: Config = toml::from_str(&format!(
            "scroll_lines = 1\npaste_collapse_lines = {}\nrequest_timeout_secs = 1\nmax_retries = {}\n",
            u32::MAX,
            u32::MAX
        ))
        .unwrap();
        min_bounds.validate().unwrap();

        for invalid in [
            "scroll_lines = 0",
            "scroll_lines = 101",
            "scroll_lines = -1",
            "paste_collapse_lines = -1",
            "paste_collapse_lines = 4294967296",
            "request_timeout_secs = 0",
            "request_timeout_secs = -5",
            "request_timeout_secs = 9223372036854775808",
            "max_retries = -1",
            "max_retries = 4294967296",
            "[presets.example]\nscroll_lines = 5",
            "[providers.p]\napi = \"responses\"\nbase_url = \"https://example.com\"\nmodels = [{ id = \"m\", scroll_lines = 5 }]",
        ] {
            assert!(toml::from_str::<Config>(invalid).is_err(), "{invalid}");
        }

        for bad in [
            Config {
                scroll_lines: 0,
                ..Config::default()
            },
            Config {
                scroll_lines: 101,
                ..Config::default()
            },
            Config {
                request_timeout_secs: 0,
                ..Config::default()
            },
            Config {
                request_timeout_secs: i64::MAX as u64 + 1,
                ..Config::default()
            },
            Config {
                model_auto_compact_token_limit: NonZeroU64::new(u64::MAX),
                ..Config::default()
            },
            Config {
                subagent_model: Some("bad model".into()),
                ..Config::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn subagent_model_resolves_options_and_falls_back_to_inherit() {
        assert_eq!(Config::default().subagent_default_model(), None);
        // With no registered models an unset choice has nothing to cycle.
        assert_eq!(
            SettingId::SubagentModel.step_value(&Config::default(), 1),
            None
        );
        let stale = Config {
            subagent_model: Some("gone/model".into()),
            ..Config::default()
        };
        assert_eq!(
            SettingId::SubagentModel.step_value(&stale, 1),
            Some(SettingPatch::SubagentModel(None))
        );

        let config: Config = toml::from_str(
            r#"
subagent_model = "helper"
[providers.p]
api = "chat-completions"
base_url = "https://example.com/v1"
models = ["active", "helper"]
[providers.q]
api = "chat-completions"
base_url = "https://example.com/v1"
models = ["other"]
"#,
        )
        .unwrap();
        // A unique bare model ID resolves to its canonical provider/model form.
        assert_eq!(config.subagent_default_model().as_deref(), Some("p/helper"));

        // `/config` cycling walks inherit, then every enabled registered model.
        let cfg = Config {
            subagent_model: None,
            ..config.clone()
        };
        assert_eq!(
            SettingId::SubagentModel.step_value(&cfg, 1),
            Some(SettingPatch::SubagentModel(Some("p/active".into())))
        );
        let last = SettingPatch::SubagentModel(Some("q/other".into()));
        assert_eq!(SettingId::SubagentModel.step_value(&cfg, -1), Some(last));
        assert_eq!(
            SettingId::SubagentModel.step_value(&config, 1),
            Some(SettingPatch::SubagentModel(Some("q/other".into())))
        );
        assert_eq!(
            SettingId::SubagentModel.step_value(&config, -1),
            Some(SettingPatch::SubagentModel(Some("p/active".into())))
        );

        // Model rows come from the shared selector, so they have no typed input
        // (empty and `default` still reset through the generic rule).
        assert_eq!(
            SettingId::SubagentModel.parse_input("default"),
            Ok(SettingPatch::SubagentModel(None))
        );
        for raw in ["inherit", "p/helper", "off"] {
            assert!(
                SettingId::SubagentModel
                    .parse_input(raw)
                    .unwrap_err()
                    .contains("Press Enter to choose"),
                "{raw:?}"
            );
        }

        let ctx = SettingContext::default();
        assert_eq!(
            Config::default().format_setting_for(SettingId::SubagentModel, ctx),
            "Inherit current model"
        );
        assert_eq!(
            config.format_setting_for(SettingId::SubagentModel, ctx),
            "helper"
        );
        assert_eq!(
            config.format_setting_input(SettingId::SubagentModel),
            String::new()
        );
        assert_eq!(
            config.setting_detail_note(SettingId::SubagentModel, ctx),
            "Applies to new subagents · Applies next turn"
        );
        assert_eq!(
            config.preview_setting_input(SettingId::SubagentModel, "p/helper", ctx),
            None
        );

        // Disabled or removed models fall back to inheriting.
        let mut disabled = config.clone();
        disabled.providers.get_mut("p").unwrap().settings.insert(
            "helper".into(),
            ModelSettings {
                enabled: Some(false),
                ..ModelSettings::default()
            },
        );
        assert_eq!(disabled.subagent_default_model(), None);
        assert_eq!(
            disabled.setting_detail_note(SettingId::SubagentModel, ctx),
            "Unavailable; subagents inherit · Applies next turn"
        );
        let removed = Config {
            subagent_model: Some("gone/model".into()),
            ..config.clone()
        };
        assert_eq!(removed.subagent_default_model(), None);
    }

    #[test]
    fn global_settings_parse_input_and_cycle_value() {
        for (input, percent) in [("1", 1), ("85%", 85), ("95 %", 95)] {
            assert_eq!(
                SettingId::AutoCompactThresholdPercent.parse_input(input),
                Ok(SettingPatch::AutoCompactThresholdPercent(Some(percent)))
            );
        }
        for bad in [
            "96",
            "100%",
            "off",
            "64k",
            "60 tokens",
            "85%%",
            "0",
            "0k",
            "-1",
            "128.5",
            ", ,",
            "abc",
            "9223372036854775808",
            "8796093022208.0m",
        ] {
            assert!(
                SettingId::AutoCompactThresholdPercent
                    .parse_input(bad)
                    .is_err(),
                "{bad}"
            );
        }

        assert_eq!(
            SettingId::RequestTimeoutSecs.parse_input("60S"),
            Ok(SettingPatch::RequestTimeoutSecs(60))
        );
        assert!(SettingId::RequestTimeoutSecs.parse_input("0").is_err());
        assert!(SettingId::RequestTimeoutSecs.parse_input("60ss").is_err());
        assert!(
            SettingId::RequestTimeoutSecs
                .parse_input("9223372036854775808")
                .is_err()
        );
        assert!(SettingId::MaxRetries.parse_input("4294967296").is_err());
        assert!(SettingId::ScrollLines.parse_input("0").is_err());
        assert!(SettingId::ScrollLines.parse_input("101").is_err());
        assert!(
            SettingId::AutoCompactThresholdPercent
                .parse_input("101%")
                .is_err()
        );
        assert_eq!(
            SettingId::AutoCompactScope.parse_input("BODY_AFTER_PREFIX"),
            Ok(SettingPatch::AutoCompactScope(
                AutoCompactScope::BodyAfterPrefix
            ))
        );
        assert!(SettingId::AutoCompactScope.parse_input("invalid").is_err());

        let mut cfg = Config::default();
        assert_eq!(
            SettingId::AutoCompactScope.cycle_value(&cfg),
            Some(SettingPatch::AutoCompactScope(
                AutoCompactScope::BodyAfterPrefix
            ))
        );
        cfg.model_auto_compact_token_limit_scope = AutoCompactScope::BodyAfterPrefix;
        assert_eq!(
            SettingId::AutoCompactScope.cycle_value(&cfg),
            Some(SettingPatch::AutoCompactScope(AutoCompactScope::Total))
        );
        assert_eq!(SettingId::ScrollLines.cycle_value(&cfg), None);
        assert_eq!(
            SettingId::AutoCompactThresholdPercent.cycle_value(&cfg),
            None
        );

        // Forgiving keywords, unit suffixes, human-readable enum labels, and `default`.
        assert_eq!(
            SettingId::AutoCompactThresholdPercent.parse_input("auto"),
            Ok(SettingPatch::AutoCompactThresholdPercent(None))
        );
        assert_eq!(
            SettingId::AutoCompactThresholdPercent.parse_input("AUTO"),
            Ok(SettingPatch::AutoCompactThresholdPercent(None))
        );
        for bad in ["60000 tokens", "64k TOK", "60,000 TOKENS"] {
            assert!(
                SettingId::AutoCompactThresholdPercent
                    .parse_input(bad)
                    .is_err()
            );
        }
        assert!(
            SettingId::AutoCompactThresholdPercent
                .parse_input("tokens")
                .is_err()
        );
        assert!(
            SettingId::AutoCompactThresholdPercent
                .parse_input("64 tokens tokens")
                .is_err()
        );

        for word in ["off", "OFF", "none", "None"] {
            assert_eq!(
                SettingId::PasteCollapseLines.parse_input(word),
                Ok(SettingPatch::PasteCollapseLines(0))
            );
            assert_eq!(
                SettingId::MaxRetries.parse_input(word),
                Ok(SettingPatch::MaxRetries(0))
            );
            assert!(SettingId::ScrollLines.parse_input(word).is_err());
            assert!(SettingId::RequestTimeoutSecs.parse_input(word).is_err());
        }
        assert_eq!(
            SettingId::ScrollLines.parse_input("5 lines"),
            Ok(SettingPatch::ScrollLines(5))
        );
        assert_eq!(
            SettingId::ScrollLines.parse_input("1 line"),
            Ok(SettingPatch::ScrollLines(1))
        );
        assert_eq!(
            SettingId::RequestTimeoutSecs.parse_input("120 sec"),
            Ok(SettingPatch::RequestTimeoutSecs(120))
        );
        assert_eq!(
            SettingId::RequestTimeoutSecs.parse_input("90 seconds"),
            Ok(SettingPatch::RequestTimeoutSecs(90))
        );
        assert_eq!(
            SettingId::MaxRetries.parse_input("2 retries"),
            Ok(SettingPatch::MaxRetries(2))
        );
        assert_eq!(
            SettingId::AutoCompactScope.parse_input("full request"),
            Ok(SettingPatch::AutoCompactScope(AutoCompactScope::Total))
        );
        assert_eq!(
            SettingId::AutoCompactScope.parse_input("After Initial Input"),
            Ok(SettingPatch::AutoCompactScope(
                AutoCompactScope::BodyAfterPrefix
            ))
        );
        for spec in SETTINGS {
            let patch = spec.id.parse_input("DeFaUlT").unwrap();
            assert!(Config::default().setting_matches(&patch), "{}", spec.key);
        }

        // Backward enum stepping wraps cleanly.
        cfg.model_auto_compact_token_limit_scope = AutoCompactScope::Total;
        assert_eq!(
            SettingId::AutoCompactScope.step_value(&cfg, -1),
            Some(SettingPatch::AutoCompactScope(
                AutoCompactScope::BodyAfterPrefix
            ))
        );
        cfg.model_auto_compact_token_limit_scope = AutoCompactScope::BodyAfterPrefix;
        assert_eq!(
            SettingId::AutoCompactScope.step_value(&cfg, -1),
            Some(SettingPatch::AutoCompactScope(AutoCompactScope::Total))
        );

        // Large-bound errors never dump raw i64::MAX / u32::MAX digits.
        for (id, bad) in [
            (SettingId::AutoCompactThresholdPercent, "0"),
            (SettingId::AutoCompactThresholdPercent, "-1"),
            (
                SettingId::AutoCompactThresholdPercent,
                "9223372036854775808",
            ),
            (SettingId::RequestTimeoutSecs, "0"),
            (SettingId::RequestTimeoutSecs, "abc"),
            (SettingId::RequestTimeoutSecs, "9223372036854775808"),
            (SettingId::PasteCollapseLines, "-1"),
            (SettingId::PasteCollapseLines, "abc"),
            (SettingId::PasteCollapseLines, "4294967296"),
            (SettingId::MaxRetries, "-1"),
            (SettingId::MaxRetries, "abc"),
            (SettingId::MaxRetries, "4294967296"),
        ] {
            let err = id.parse_input(bad).unwrap_err();
            for raw in [
                "9223372036854775807",
                "9,223,372,036,854,775,807",
                "4294967295",
                "4,294,967,295",
            ] {
                assert!(
                    !err.contains(raw),
                    "{id:?}({bad:?}) leaked {raw} in {err:?}"
                );
            }
        }
        assert_eq!(
            SettingId::PasteCollapseLines.parse_input("-1").unwrap_err(),
            "Enter 0 or a positive whole number"
        );
        assert_eq!(
            SettingId::RequestTimeoutSecs.parse_input("0").unwrap_err(),
            "Enter a whole number of at least 1"
        );
    }

    #[test]
    fn setting_context_detail_notes_and_live_previews_match_compaction_math() {
        let cfg: Config = toml::from_str(
            r#"
default_model = "p/inherited"

[presets.big]
context_window = 200000

[providers.p]
api = "responses"
base_url = "https://example.com/v1"
models = [
  { id = "inherited", preset = "big" },
  { id = "plain" },
  { id = "shared", context_window = 300000 },
]

[providers.q]
api = "responses"
base_url = "https://example.org/v1"
models = ["shared", "unique"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.setting_context(None).context_window, Some(200_000));
        assert_eq!(cfg.setting_context(Some("p/plain")).context_window, None);
        assert_eq!(
            cfg.setting_context(Some("p/shared")).context_window,
            Some(300_000)
        );
        assert_eq!(
            cfg.setting_context(Some("inherited")).context_window,
            Some(200_000)
        );
        assert_eq!(cfg.setting_context(Some("shared")).context_window, None);
        assert_eq!(cfg.setting_context(Some("missing")).context_window, None);

        let default_ctx = SettingContext::default();
        assert_eq!(default_ctx.effective_window(), (128_000, false));
        let model_ctx = SettingContext {
            context_window: Some(200_000),
            session_memory: None,
        };
        assert_eq!(model_ctx.effective_window(), (200_000, true));

        let base = Config::default();
        assert_eq!(
            base.setting_detail_note(SettingId::AutoCompactThresholdPercent, default_ctx),
            "Triggers at 96,000 tokens (128k default) · Default: 75% · Next turn"
        );
        assert_eq!(
            base.setting_detail_note(SettingId::AutoCompactThresholdPercent, model_ctx),
            "Triggers at 150,000 tokens (200k model) · Default: 75% · Next turn"
        );
        assert_eq!(
            base.setting_detail_note(SettingId::AutoCompactScope, default_ctx),
            "Config: total · Default: Full request · Applies next turn"
        );

        let custom = Config {
            model_auto_compact_token_limit: NonZeroU64::new(204_800),
            model_auto_compact_token_limit_scope: AutoCompactScope::BodyAfterPrefix,
            ..Config::default()
        };
        assert_eq!(
            custom.format_setting_for(SettingId::AutoCompactThresholdPercent, default_ctx),
            "95% (legacy)"
        );
        assert_eq!(
            custom.setting_detail_note(SettingId::AutoCompactThresholdPercent, default_ctx),
            "Legacy limit: 121,600 tokens · Enter a percentage to replace it"
        );
        assert_eq!(
            custom.setting_detail_note(SettingId::AutoCompactScope, default_ctx),
            "Config: body_after_prefix · Default: Full request · Applies next turn"
        );

        // Live previews.
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "", default_ctx),
            Some(SettingPreview {
                text: "→ 75% of 128k default = 96,000 tokens".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "auto", model_ctx),
            Some(SettingPreview {
                text: "→ 75% of 200k model = 150,000 tokens".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "95%", default_ctx),
            Some(SettingPreview {
                text: "→ 95% of 128k default = 121,600 tokens".to_owned()
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "96%", model_ctx),
            None
        );
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "abc", default_ctx),
            None
        );
        let odd_ctx = SettingContext {
            context_window: Some(1_001),
            session_memory: None,
        };
        assert_eq!(
            base.preview_setting_input(SettingId::AutoCompactThresholdPercent, "33", odd_ctx),
            Some(SettingPreview {
                text: "→ 33% of 1,001 model = 330 tokens".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::ScrollLines, "5", default_ctx),
            Some(SettingPreview {
                text: "→ 5 lines per wheel step".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::PasteCollapseLines, "0", default_ctx),
            Some(SettingPreview {
                text: "→ off (line limit disabled)".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::RequestTimeoutSecs, "120", default_ctx),
            Some(SettingPreview {
                text: "→ 120s timeout".to_owned(),
            })
        );
        assert_eq!(
            base.preview_setting_input(SettingId::MaxRetries, "3", default_ctx),
            Some(SettingPreview {
                text: "→ 3 retries".to_owned(),
            })
        );
    }

    #[test]
    fn setting_spec_matches_query_fields_keywords_and_multi_word_and() {
        let matched = |query: &str| -> Vec<SettingId> {
            SETTINGS
                .iter()
                .filter(|spec| spec.matches_query(query))
                .map(|spec| spec.id)
                .collect()
        };

        assert_eq!(matched("").len(), SETTINGS.len());
        assert_eq!(matched("   \t\n  ").len(), SETTINGS.len());
        assert_eq!(matched("rto"), vec![SettingId::RequestTimeoutSecs]);
        assert_eq!(matched("RTO"), vec![SettingId::RequestTimeoutSecs]);
        assert_eq!(matched("BACKOFF"), vec![SettingId::MaxRetries]);
        assert_eq!(
            matched("network"),
            vec![SettingId::RequestTimeoutSecs, SettingId::MaxRetries]
        );
        assert_eq!(matched("network http"), vec![SettingId::RequestTimeoutSecs]);
        assert_eq!(matched("network backoff"), vec![SettingId::MaxRetries]);
        assert_eq!(
            matched("paste_collapse"),
            vec![SettingId::PasteCollapseLines]
        );
        assert_eq!(
            matched("interface"),
            vec![
                SettingId::ScrollLines,
                SettingId::PasteCollapseLines,
                SettingId::Notifications
            ]
        );
        assert_eq!(
            matched("headroom"),
            vec![SettingId::AutoCompactThresholdPercent]
        );
        assert_eq!(
            matched("body_after_prefix"),
            vec![SettingId::AutoCompactScope]
        );
        assert_eq!(matched("INITIAL"), vec![SettingId::AutoCompactScope]);
        assert_eq!(
            matched("compact turn"),
            vec![SettingId::AutoCompactThresholdPercent]
        );
        assert!(matched("rto retries").is_empty());
        assert!(matched("definitely-nonexistent").is_empty());
        assert!(matched("CAFÉ").is_empty());
    }

    #[test]
    fn global_settings_to_document_and_save_diffing() {
        let mut config = valid_config();
        let default_doc = config.to_document().unwrap().to_string();
        for key in [
            "scroll_lines",
            "paste_collapse_lines",
            "request_timeout_secs",
            "max_retries",
            "subagent_model",
        ] {
            assert!(!default_doc.contains(key), "{key} in:\n{default_doc}");
        }

        config.scroll_lines = 7;
        config.paste_collapse_lines = 0;
        config.request_timeout_secs = 45;
        config.max_retries = 0;
        config.subagent_model = Some("p/test".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("scroll_lines = 7"));
        assert!(text.contains("paste_collapse_lines = 0"));
        assert!(text.contains("request_timeout_secs = 45"));
        assert!(text.contains("max_retries = 0"));
        assert!(text.contains("subagent_model = \"p/test\""));

        // Unrelated provider edit keeps the 5 settings and their inline comments.
        fs::write(
            &path,
            text.replace("scroll_lines = 7", "scroll_lines = 7 # keep"),
        )
        .unwrap();
        config.providers.get_mut("p").unwrap().name = Some("Primary".into());
        config.save(&path).unwrap();
        let after_provider = fs::read_to_string(&path).unwrap();
        assert!(after_provider.contains("scroll_lines = 7 # keep"));
        assert_eq!(Config::load(&path).unwrap().unwrap(), config);

        // Reverting to defaults removes the keys cleanly.
        config.scroll_lines = DEFAULT_SCROLL_LINES;
        config.paste_collapse_lines = DEFAULT_PASTE_COLLAPSE_LINES;
        config.request_timeout_secs = DEFAULT_REQUEST_TIMEOUT_SECS;
        config.max_retries = DEFAULT_MAX_RETRIES;
        config.subagent_model = None;
        config.save(&path).unwrap();
        let after_reset = fs::read_to_string(&path).unwrap();
        for key in [
            "scroll_lines",
            "paste_collapse_lines",
            "request_timeout_secs",
            "max_retries",
            "subagent_model",
        ] {
            assert!(!after_reset.contains(key), "{key} in:\n{after_reset}");
        }
    }

    #[test]
    fn save_refuses_to_overwrite_a_malformed_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "not valid = [toml").unwrap();
        let config = Config {
            scroll_lines: 9,
            ..Config::default()
        };
        let error = config.save(&path).unwrap_err().to_string();
        assert!(error.contains("left unchanged"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "not valid = [toml");

        // A malformed value the parser rejects is equally protected.
        fs::write(&path, "scroll_lines = \"many\"\n").unwrap();
        let error = config.save(&path).unwrap_err().to_string();
        assert!(error.contains("not a valid configuration"), "{error}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "scroll_lines = \"many\"\n"
        );

        // A missing file is still created from the snapshot.
        let fresh = dir.path().join("nested").join("config.toml");
        config.save(&fresh).unwrap();
        assert_eq!(Config::load(&fresh).unwrap().unwrap(), config);
    }

    #[test]
    fn save_edits_preserves_concurrent_changes_to_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let base: Config = toml::from_str("scroll_lines = 5\nmax_retries = 2\n").unwrap();
        base.save(&path).unwrap();

        // Another session changes a setting this editor never touched.
        let mut other = Config::load(&path).unwrap().unwrap();
        other.max_retries = 7;
        other.save(&path).unwrap();

        // This editor only changed scroll_lines, diffed against its own baseline.
        let mut mine = base.clone();
        mine.scroll_lines = 12;
        mine.save_edits(&path, &base).unwrap();
        let disk = Config::load(&path).unwrap().unwrap();
        assert_eq!(disk.scroll_lines, 12);
        assert_eq!(disk.max_retries, 7, "the concurrent edit must survive");

        // Without a baseline every difference from disk is written, as before.
        let stale = Config {
            scroll_lines: 20,
            ..base.clone()
        };
        stale.save(&path).unwrap();
        let disk = Config::load(&path).unwrap().unwrap();
        assert_eq!(disk.scroll_lines, 20);
        assert_eq!(disk.max_retries, 2);
    }

    #[test]
    fn subagent_effort_selector_previews_the_override_subagents_get() {
        let config: Config = toml::from_str(
            r#"
subagent_model = "p/smart"
[presets.reasoner]
thinking.default_effort = "low"
thinking.efforts = ["low", "high"]
[providers.p]
api = "responses"
base_url = "https://example.com/v1"
models = [{ id = "smart", preset = "reasoner", effort = "high" }]
"#,
        )
        .unwrap();

        // `/effort` keeps its rows keyed to the model's configured default: the
        // Default row removes the saved override, so it previews the preset.
        let effort_rows = config.effort_options("p/smart");
        assert_eq!(effort_rows[0].detail, "reasoning.effort = \"low\"");

        // The subagent selector's Default sends the override, so it previews it.
        let rows = config.setting_choices(SettingId::SubagentEffort);
        assert_eq!(rows[0].label, "Default");
        assert_eq!(rows[0].detail, "reasoning.effort = \"high\"");
        assert!(rows.iter().any(|row| row.label == "High"), "{rows:?}");
    }

    #[test]
    fn model_choices_report_a_missing_api_key_environment_variable() {
        let config: Config = toml::from_str(
            r#"
[providers.p]
api = "responses"
base_url = "https://example.com/v1"
api_key_env = "NEXI_TEST_CHOICE_KEY_MISSING_5C2"
name = "Cloud"
models = ["m"]
"#,
        )
        .unwrap();
        let rows = config.model_choices();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "m");
        assert_eq!(rows[0].provider, "Cloud");
        assert_eq!(
            rows[0].detail,
            "ID  p/m · Environment variable NEXI_TEST_CHOICE_KEY_MISSING_5C2 is not set"
        );
        // The same availability flag drives `list_models` metadata.
        let registered = config.registered_models();
        assert!(!registered[0].available);
    }

    #[test]
    fn subagent_model_rejects_and_hides_control_characters() {
        let escaped: Config = toml::from_str("subagent_model = \"p/m\\u001b[2J\"\n").unwrap();
        assert!(escaped.validate().is_err());
        assert!(
            escaped.subagent_model.is_some(),
            "the value is kept, not dropped"
        );
        assert!(
            SettingPatch::SubagentModel(Some("p/m\u{1b}[2J".into()))
                .validate()
                .is_err()
        );

        // Rendering strips the escape byte even for a config loaded without validation.
        let shown = escaped.format_setting_for(SettingId::SubagentModel, SettingContext::default());
        assert_eq!(shown, "p/m[2J");
        assert!(!shown.contains('\u{1b}'));

        // Provider model ids get the same rule.
        let bad: Config = toml::from_str(
            r#"
[providers.p]
api = "responses"
base_url = "https://example.com/v1"
models = ["m\u001b[2J"]
"#,
        )
        .unwrap();
        let error = bad.validate().unwrap_err().to_string();
        assert!(error.contains("control characters"), "{error}");
    }

    #[test]
    fn save_setting_creates_patches_preserves_and_rejects_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let missing_dir = dir.path().join("nested").join("nexi-agent");
        let path = missing_dir.join("config.toml");

        // Invalid patch on missing path does not create parent dir or file.
        assert!(Config::save_setting(&path, SettingPatch::ScrollLines(0)).is_err());
        assert!(!missing_dir.exists());

        // Default patch on missing path returns defaults without creating parent dir or file.
        for default_patch in [
            SettingPatch::AutoCompactThresholdPercent(None),
            SettingPatch::AutoCompactScope(AutoCompactScope::Total),
            SettingPatch::ScrollLines(DEFAULT_SCROLL_LINES),
            SettingPatch::MaxRetries(DEFAULT_MAX_RETRIES),
        ] {
            assert_eq!(
                Config::save_setting(&path, default_patch).unwrap(),
                Config::default()
            );
            assert!(!missing_dir.exists());
            assert!(!path.exists());
        }

        // Valid patch creates missing parent dir (0700) and file (0600) with no stray .tmp.
        let created = Config::save_setting(&path, SettingPatch::ScrollLines(6)).unwrap();
        assert_eq!(created.scroll_lines, 6);
        assert!(path.exists());
        #[cfg(unix)]
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&missing_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let entries: Vec<_> = fs::read_dir(&missing_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml"]);

        // Existing file starting with a comment + table (no top-level keys) plus concurrent edits.
        let initial = "\
# Top comment
[providers.demo]
api = \"responses\"
base_url = \"https://example.com/v1\"
models = [\"m1\"]
";
        fs::write(&path, initial).unwrap();
        let updated = Config::save_setting(&path, SettingPatch::MaxRetries(5)).unwrap();
        assert_eq!(updated.max_retries, 5);
        assert_eq!(updated.providers["demo"].models, vec!["m1"]);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Top comment"));

        // Add inline comment & unrelated concurrent edit on disk; save_setting preserves both.
        let with_concurrent =
            format!("default_model = \"demo/m1\"\nrequest_timeout_secs = 90 # fast\n{text}");
        fs::write(&path, &with_concurrent).unwrap();
        let updated = Config::save_setting(&path, SettingPatch::RequestTimeoutSecs(60)).unwrap();
        assert_eq!(updated.default_model, "demo/m1");
        assert_eq!(updated.request_timeout_secs, 60);
        assert_eq!(updated.max_retries, 5);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("request_timeout_secs = 60 # fast"));

        // Invalid patch leaves existing file bytes untouched.
        assert!(
            Config::save_setting(&path, SettingPatch::RequestTimeoutSecs(i64::MAX as u64 + 1))
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        // Pre-existing invalid config (both api_key and api_key_env) is rejected untouched.
        let both_auth = "\
default_model = \"demo/m1\"
[providers.demo]
api = \"responses\"
base_url = \"https://example.com/v1\"
api_key = \"sk-test-123\"
api_key_env = \"DEMO_KEY\"
models = [\"m1\"]
";
        fs::write(&path, both_auth).unwrap();
        assert!(Config::save_setting(&path, SettingPatch::ScrollLines(4)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), both_auth);

        // Pre-existing invalid TOML syntax is rejected untouched.
        let broken = "scroll_lines = [";
        fs::write(&path, broken).unwrap();
        assert!(Config::save_setting(&path, SettingPatch::ScrollLines(4)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn command_output_limit_bytes_clamps_to_the_readers_range() {
        use crate::commands::log::{MAX_OUTPUT_LIMIT, MIN_OUTPUT_LIMIT, READ_LIMIT};
        let default = Config::default();
        assert_eq!(default.command_output_limit_bytes as usize, READ_LIMIT);
        // The default is not written back to disk.
        assert_eq!(default.command_output_limit_bytes, READ_LIMIT as u32);
        let parsed: Config = toml::from_str("command_output_limit_bytes = 131072").unwrap();
        assert_eq!(parsed.command_output_limit_bytes, 131_072);
        parsed.validate().unwrap();
        // A silent cap would hide output, so values outside the range are errors.
        for value in [
            0u32,
            1,
            MIN_OUTPUT_LIMIT as u32 - 1,
            MAX_OUTPUT_LIMIT as u32 + 1,
        ] {
            assert!(
                toml::from_str::<Config>(&format!("command_output_limit_bytes = {value}")).is_err(),
                "{value}"
            );
        }
        for value in [MIN_OUTPUT_LIMIT as u32, MAX_OUTPUT_LIMIT as u32] {
            toml::from_str::<Config>(&format!("command_output_limit_bytes = {value}")).unwrap();
        }
    }

    #[test]
    fn read_budget_keys_default_validate_and_omit_defaults() {
        let default = Config::default();
        assert_eq!(default.read_max_lines, 2_000);
        assert_eq!(default.read_max_line_bytes, 2_000);
        assert_eq!(default.read_max_output_bytes, 48 * 1024);
        assert_eq!(default.read_max_image_bytes, 5 * 1024 * 1024);
        // A configuration equal to the defaults writes none of the keys.
        let text = toml_text(&default);
        for key in [
            "read_max_lines",
            "read_max_line_bytes",
            "read_max_output_bytes",
            "read_max_image_bytes",
        ] {
            assert!(!text.contains(key), "{key} in {text}");
        }

        let parsed: Config = toml::from_str(
            "read_max_lines = 4000\n\
             read_max_line_bytes = 4096\n\
             read_max_output_bytes = 65536\n\
             read_max_image_bytes = 1048576",
        )
        .unwrap();
        assert_eq!(parsed.read_max_lines, 4_000);
        assert_eq!(parsed.read_max_line_bytes, 4_096);
        assert_eq!(parsed.read_max_output_bytes, 65_536);
        assert_eq!(parsed.read_max_image_bytes, 1_048_576);
        parsed.validate().unwrap();
        // Equality covers every new field.
        assert_ne!(parsed, default);

        // Out-of-range values are errors, never a silent clamp.
        for (key, bad, good) in [
            ("read_max_lines", 0u32, 1u32),
            ("read_max_lines", 100_001, 100_000),
            ("read_max_line_bytes", 0, 1),
            ("read_max_line_bytes", 1_048_577, 1_048_576),
            ("read_max_output_bytes", 319, 320),
            ("read_max_output_bytes", 1_048_577, 1_048_576),
            ("read_max_image_bytes", 0, 1),
            ("read_max_image_bytes", 20_971_521, 20_971_520),
        ] {
            assert!(
                toml::from_str::<Config>(&format!("{key} = {bad}")).is_err(),
                "{key} = {bad}"
            );
            toml::from_str::<Config>(&format!("{key} = {good}"))
                .unwrap()
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn tool_result_limit_bytes_defaults_validates_and_omits_the_default() {
        let default = Config::default();
        assert_eq!(default.tool_result_limit_bytes, 65_536);
        // The default is not written back to disk.
        assert!(!toml_text(&default).contains("tool_result_limit_bytes"));
        let parsed: Config = toml::from_str("tool_result_limit_bytes = 131072").unwrap();
        assert_eq!(parsed.tool_result_limit_bytes, 131_072);
        parsed.validate().unwrap();
        // Values outside the shared reader range are errors, never a clamp.
        for value in [0u32, 4095, 262_145] {
            assert!(
                toml::from_str::<Config>(&format!("tool_result_limit_bytes = {value}")).is_err(),
                "{value}"
            );
        }
        for value in [4096u32, 262_144] {
            toml::from_str::<Config>(&format!("tool_result_limit_bytes = {value}"))
                .unwrap()
                .validate()
                .unwrap();
        }
        // Equality covers the new field.
        assert_ne!(parsed, default);
        let mut same = default.clone();
        same.tool_result_limit_bytes = 131_072;
        assert_eq!(parsed, same);
    }

    #[test]
    fn config_example_toml_parses_and_validates() {
        let example: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        example.validate().unwrap();
    }

    struct EnvGuard(&'static str);

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            // SAFETY: Each test using EnvGuard passes a unique variable name.
            unsafe { std::env::set_var(name, value) };
            Self(name)
        }

        fn unset(name: &'static str) -> Self {
            // SAFETY: Each test using EnvGuard passes a unique variable name.
            unsafe { std::env::remove_var(name) };
            Self(name)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: Restores the unique test-only environment variable.
            unsafe { std::env::remove_var(self.0) };
        }
    }

    #[test]
    fn registered_models_orders_filters_and_redacts_secrets() {
        assert!(Config::default().registered_models().is_empty());

        const SET_ENV: &str = "NEXI_TEST_REG_MODELS_SET_7A1B";
        const BLANK_ENV: &str = "NEXI_TEST_REG_MODELS_BLANK_7A1B";
        const MISSING_ENV: &str = "NEXI_TEST_REG_MODELS_MISSING_7A1B";
        let _set = EnvGuard::set(SET_ENV, "sk-test-env-999");
        let _blank = EnvGuard::set(BLANK_ENV, "   \t ");
        let _missing = EnvGuard::unset(MISSING_ENV);

        let mut alpha = bare_provider();
        alpha.name = Some("Alpha AI".into());
        alpha.api = Api::ChatCompletions;
        alpha.base_url = "https://user:pass@secret-host.example/v1".into();
        alpha.api_key = Some("sk-super-secret-inline".into());
        alpha.headers = BTreeMap::from([("X-Secret-Header".into(), "hdr-secret-val".into())]);
        alpha.models = vec![
            "second".into(),
            "first".into(),
            "off-direct".into(),
            "off-preset".into(),
        ];
        alpha.settings.insert(
            "second".into(),
            ModelSettings {
                display_name: Some("  Second Model  ".into()),
                description: Some("  Fast helper  ".into()),
                api: Some(Api::Responses),
                context_window: NonZeroU64::new(128_000),
                max_input_tokens: NonZeroU64::new(100_000),
                max_output_tokens: NonZeroU64::new(8_192),
                input_modalities: Some(vec![Modality::Text, Modality::Image]),
                output_modalities: Some(vec![Modality::Text]),
                capabilities: Some(Capabilities {
                    tool_calling: Some(Tristate::Disabled),
                    ..Capabilities::default()
                }),
                pricing: Some(Pricing {
                    input_per_million: Some(0.5),
                    output_per_million: Some(2.0),
                    cache_read_per_million: Some(0.1),
                    cache_write_per_million: None,
                }),
                advanced: Some(Advanced {
                    headers: BTreeMap::from([("X-Model-Secret".into(), "model-hdr-secret".into())]),
                    extra_params: BTreeMap::from([(
                        "secret_param".into(),
                        toml::Value::String("extra-secret".into()),
                    )]),
                    ..Advanced::default()
                }),
                ..ModelSettings::default()
            },
        );
        alpha.settings.insert(
            "first".into(),
            ModelSettings {
                display_name: Some("   ".into()),
                description: Some(String::new()),
                pricing: Some(Pricing {
                    input_per_million: None,
                    output_per_million: None,
                    cache_read_per_million: Some(0.1),
                    cache_write_per_million: Some(0.2),
                }),
                ..ModelSettings::default()
            },
        );
        alpha.settings.insert(
            "off-direct".into(),
            ModelSettings {
                enabled: Some(false),
                ..ModelSettings::default()
            },
        );
        alpha.settings.insert(
            "off-preset".into(),
            ModelSettings {
                preset: Some("hidden".into()),
                ..ModelSettings::default()
            },
        );

        let mut zeta = bare_provider();
        zeta.name = Some("   ".into());
        zeta.api_key_env = Some(SET_ENV.into());
        zeta.models = vec!["only".into()];
        zeta.settings.insert(
            "only".into(),
            ModelSettings {
                pricing: Some(Pricing {
                    input_per_million: Some(1.25),
                    output_per_million: None,
                    cache_read_per_million: None,
                    cache_write_per_million: None,
                }),
                ..ModelSettings::default()
            },
        );

        let mut local = bare_provider();
        local.models = vec!["m".into()];

        let mut blank_env = bare_provider();
        blank_env.api_key_env = Some(BLANK_ENV.into());
        blank_env.models = vec!["m".into()];

        let mut missing_env = bare_provider();
        missing_env.api_key_env = Some(MISSING_ENV.into());
        missing_env.models = vec!["m".into()];

        let mut providers = BTreeMap::new();
        providers.insert("zeta".into(), zeta);
        providers.insert("missing-env".into(), missing_env);
        providers.insert("local".into(), local);
        providers.insert("blank-env".into(), blank_env);
        providers.insert("alpha".into(), alpha);

        let config = Config {
            presets: BTreeMap::from([(
                "hidden".into(),
                ModelSettings {
                    enabled: Some(false),
                    ..ModelSettings::default()
                },
            )]),
            providers,
            ..Config::default()
        };

        let models = config.registered_models();
        let ids: Vec<&str> = models.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "alpha/second",
                "alpha/first",
                "blank-env/m",
                "local/m",
                "missing-env/m",
                "zeta/only",
            ]
        );

        assert_eq!(models[0].provider, "alpha");
        assert_eq!(models[0].provider_name, "Alpha AI");
        assert_eq!(models[0].model, "second");
        assert_eq!(models[0].display_name.as_deref(), Some("Second Model"));
        assert_eq!(models[0].description.as_deref(), Some("Fast helper"));
        assert_eq!(models[0].api, "responses");
        assert!(models[0].available);
        assert_eq!(models[0].unavailable_reason, None);
        assert_eq!(models[0].context_window, Some(128_000));
        assert_eq!(models[0].max_input_tokens, Some(100_000));
        assert_eq!(models[0].max_output_tokens, Some(8_192));
        assert_eq!(
            models[0].input_modalities,
            Some(vec!["text".into(), "image".into()])
        );
        assert_eq!(models[0].output_modalities, Some(vec!["text".into()]));
        assert!(!models[0].thinking);
        assert_eq!(models[0].effort, None);
        assert!(!models[0].tool_calling);
        assert_eq!(
            models[0].pricing,
            Some(ModelPricing {
                input_per_million: Some(0.5),
                output_per_million: Some(2.0),
            })
        );

        assert_eq!(models[1].display_name, None);
        assert_eq!(models[1].description, None);
        assert_eq!(models[1].api, "chat-completions");
        assert!(models[1].tool_calling);
        assert_eq!(models[1].pricing, None);

        assert!(!models[2].available);
        assert_eq!(
            models[2].unavailable_reason.as_deref(),
            Some("Environment variable NEXI_TEST_REG_MODELS_BLANK_7A1B is not set")
        );
        assert!(models[3].available);
        assert_eq!(models[3].unavailable_reason, None);
        assert!(!models[4].available);
        assert_eq!(
            models[4].unavailable_reason.as_deref(),
            Some("Environment variable NEXI_TEST_REG_MODELS_MISSING_7A1B is not set")
        );
        assert!(models[5].available);
        assert_eq!(models[5].provider_name, "zeta");

        let serialized = serde_json::to_string(&models).unwrap();
        for forbidden in [
            "sk-super-secret-inline",
            "sk-test-env-999",
            "secret-host.example",
            "user:pass",
            "X-Secret-Header",
            "hdr-secret-val",
            "X-Model-Secret",
            "model-hdr-secret",
            "secret_param",
            "extra-secret",
            "api_key",
            "base_url",
            "headers",
            "extra_params",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "serialized registered_models leaked {forbidden:?}: {serialized}"
            );
        }

        let json_models: Vec<serde_json::Value> = serde_json::from_str(&serialized).unwrap();
        let first_obj = json_models[1].as_object().unwrap();
        for omitted in [
            "display_name",
            "description",
            "unavailable_reason",
            "context_window",
            "max_input_tokens",
            "max_output_tokens",
            "input_modalities",
            "output_modalities",
            "effort",
            "pricing",
        ] {
            assert!(!first_obj.contains_key(omitted), "{first_obj:?}");
        }
        let zeta_pricing = json_models[5]["pricing"].as_object().unwrap();
        assert_eq!(
            zeta_pricing.get("input_per_million"),
            Some(&serde_json::json!(1.25))
        );
        assert!(!zeta_pricing.contains_key("output_per_million"));
    }

    #[test]
    fn registered_models_resolves_thinking_and_effort_consistently() {
        let config: Config = toml::from_str(
            r#"
            [presets.reasoner]
            thinking.default_effort = "low"
            thinking.efforts = ["low", "high"]
            [presets.disabled-think]
            thinking.support = "disabled"
            [providers.alpha]
            api = "responses"
            base_url = "https://example.com/v1"
            models = [
                "plain",
                { id = "smart", preset = "reasoner", effort = "high" },
                { id = "bad-override", preset = "reasoner", effort = "medium" },
                { id = "no-think", preset = "disabled-think", effort = "low" },
                { id = "enabled-only", thinking.support = "enabled" },
                { id = "legacy", reasoning_effort = "medium" },
                { id = "explicit-off", effort = "off" },
                { id = "enabled-off", thinking.support = "enabled", effort = "off" },
                { id = "budget-only", thinking.budget = 4096 },
            ]
            "#,
        )
        .unwrap();

        let raw = config.registered_models();
        let expanded = config.with_efforts().registered_models();
        assert_eq!(raw, expanded);

        let summary: Vec<(&str, bool, Option<&str>)> = raw
            .iter()
            .map(|entry| {
                (
                    entry.model.as_str(),
                    entry.thinking,
                    entry.effort.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("plain", false, None),
                ("smart", true, Some("high")),
                ("bad-override", true, Some("low")),
                ("no-think", false, None),
                ("enabled-only", true, None),
                ("legacy", true, Some("medium")),
                ("explicit-off", false, Some("off")),
                ("enabled-off", true, Some("off")),
                ("budget-only", true, None),
            ]
        );
    }

    #[test]
    fn resolve_model_handles_canonical_slashes_ambiguity_and_errors() {
        let config: Config = toml::from_str(
            r#"
            [presets.hidden]
            enabled = false
            [providers.openai]
            api = "responses"
            base_url = "https://api.openai.com/v1"
            models = [
                "gpt-4.1",
                "unique-a",
                { id = "disabled-a", enabled = false },
                { id = "both-off", enabled = false },
                "partial",
            ]
            [providers.openai-chat]
            api = "chat-completions"
            base_url = "https://api.openai.com/v1"
            models = [
                "gpt-4.1",
                { id = "both-off", enabled = false },
                { id = "partial", preset = "hidden" },
            ]
            [providers.openrouter]
            api = "chat-completions"
            base_url = "https://openrouter.ai/api/v1"
            models = ["openai/gpt-4o", "anthropic/claude-sonnet"]
            "#,
        )
        .unwrap();

        assert_eq!(
            config.resolve_model("  openai/gpt-4.1 \n").unwrap(),
            ResolvedModel {
                provider_key: "openai".into(),
                model_id: "gpt-4.1".into(),
                canonical: "openai/gpt-4.1".into(),
            }
        );
        assert_eq!(
            config.resolve_model("openrouter/openai/gpt-4o").unwrap(),
            ResolvedModel {
                provider_key: "openrouter".into(),
                model_id: "openai/gpt-4o".into(),
                canonical: "openrouter/openai/gpt-4o".into(),
            }
        );
        assert_eq!(
            config.resolve_model("anthropic/claude-sonnet").unwrap(),
            ResolvedModel {
                provider_key: "openrouter".into(),
                model_id: "anthropic/claude-sonnet".into(),
                canonical: "openrouter/anthropic/claude-sonnet".into(),
            }
        );
        assert_eq!(
            config.resolve_model("unique-a").unwrap(),
            ResolvedModel {
                provider_key: "openai".into(),
                model_id: "unique-a".into(),
                canonical: "openai/unique-a".into(),
            }
        );
        // Only one matching provider is enabled, so the bare ID resolves unambiguously.
        assert_eq!(
            config.resolve_model("partial").unwrap(),
            ResolvedModel {
                provider_key: "openai".into(),
                model_id: "partial".into(),
                canonical: "openai/partial".into(),
            }
        );

        let ambiguous = config.resolve_model("gpt-4.1").unwrap_err().to_string();
        assert_eq!(
            ambiguous,
            "Model 'gpt-4.1' is ambiguous; use one of: openai/gpt-4.1, openai-chat/gpt-4.1"
        );

        assert_eq!(
            config
                .resolve_model("openai/disabled-a")
                .unwrap_err()
                .to_string(),
            "Model 'openai/disabled-a' is disabled"
        );
        assert_eq!(
            config
                .resolve_model("openai-chat/partial")
                .unwrap_err()
                .to_string(),
            "Model 'openai-chat/partial' is disabled"
        );
        assert_eq!(
            config.resolve_model("disabled-a").unwrap_err().to_string(),
            "Model 'openai/disabled-a' is disabled"
        );
        let both_off = config.resolve_model("both-off").unwrap_err().to_string();
        assert!(both_off.contains("disabled"), "{both_off}");
        assert!(both_off.contains("openai/both-off"), "{both_off}");
        assert!(both_off.contains("openai-chat/both-off"), "{both_off}");

        for unknown in ["nope", "openai/nope", "ghost/gpt-4.1"] {
            assert_eq!(
                config.resolve_model(unknown).unwrap_err().to_string(),
                format!(
                    "Model '{unknown}' is not registered in config.toml. Call list_models to see available models."
                )
            );
        }
        assert!(config.resolve_model("").is_err());
        assert!(config.resolve_model("   ").is_err());
    }

    #[test]
    fn available_efforts_parse_validate_and_thinking_consistency() {
        assert_eq!(available_efforts(None), Effort::ALL.to_vec());

        let mut config: Config = toml::from_str(
            r#"
            [presets.base]
            thinking.efforts = ["high", "low", "off", "max"]
            thinking.mapping = { off = "omit", low = 1024, high = "deep", max = "unsupported" }

            [presets.child-base]
            thinking.efforts = ["max", "low", "low", "minimal", "off"]
            thinking.mapping = { low = false, minimal = "unsupported" }

            [providers.alpha]
            api = "responses"
            base_url = "https://example.com/v1"
            models = [
                "plain",
                { id = "from-preset", preset = "base" },
                { id = "from-preset-unsup", preset = "base", thinking.default_effort = "low" },
                { id = "override-list", preset = "child-base", thinking.efforts = ["high", "low", "high"], thinking.mapping = { high = "custom", low = 2048 } },
                { id = "disabled", thinking.support = "disabled", thinking.efforts = ["low", "high"] },
                { id = "disabled-budget", thinking.support = "disabled", thinking.default_effort = "high", thinking.budget = 4096 },
                { id = "empty", thinking.efforts = [] },
                { id = "only-off-left", thinking.efforts = ["off", "low", "high"], thinking.mapping = { low = "unsupported", high = "unsupported" } },
                { id = "all-unsupported", thinking.efforts = ["low", "high"], thinking.mapping = { low = "unsupported", high = "unsupported" } },
                { id = "auto-only-off", thinking.support = "auto", thinking.mapping = { minimal = "unsupported", low = "unsupported", medium = "unsupported", high = "unsupported", xhigh = "unsupported", max = "unsupported" } },
                { id = "auto-all-unsup", thinking.support = "auto", thinking.mapping = { off = "unsupported", minimal = "unsupported", low = "unsupported", medium = "unsupported", high = "unsupported", xhigh = "unsupported", max = "unsupported" } },
                { id = "def-unsup-list", thinking.efforts = ["off", "low"], thinking.default_effort = "low", thinking.mapping = { low = "unsupported" } },
                { id = "def-unsup-nolist", thinking.default_effort = "high", thinking.mapping = { high = "unsupported" } },
                { id = "enabled-all-unsup", thinking.support = "enabled", thinking.efforts = ["low"], thinking.mapping = { low = "unsupported" } },
                { id = "bool-mapped", preset = "child-base" },
                { id = "dup-order", thinking.efforts = ["high", "low", "high", "off", "low"] },
            ]
            "#,
        )
        .unwrap();
        config
            .effort_overrides
            .insert("alpha/from-preset".into(), Effort::High);
        config
            .effort_overrides
            .insert("alpha/from-preset-unsup".into(), Effort::Max);

        let eff = |model: &str| {
            available_efforts(config.effective_model_settings("alpha", model).as_ref())
        };
        assert_eq!(eff("plain"), Effort::ALL.to_vec());
        assert_eq!(
            eff("from-preset"),
            vec![Effort::Off, Effort::Low, Effort::High]
        );
        // Preset mapping merges key-by-key, while child `efforts` replaces wholesale and deduplicates.
        assert_eq!(eff("override-list"), vec![Effort::Low, Effort::High]);
        let merged = config
            .effective_model_settings("alpha", "override-list")
            .unwrap();
        let mapping = &merged.thinking.as_ref().unwrap().mapping;
        assert_eq!(
            mapping.get(&Effort::Minimal),
            Some(&EffortValue::Unsupported)
        );
        assert_eq!(mapping.get(&Effort::Low), Some(&EffortValue::Tokens(2048)));
        assert_eq!(
            mapping.get(&Effort::High),
            Some(&EffortValue::String("custom".into()))
        );

        assert!(eff("disabled").is_empty());
        assert!(eff("empty").is_empty());
        assert_eq!(eff("only-off-left"), vec![Effort::Off]);
        assert!(eff("all-unsupported").is_empty());
        assert!(eff("enabled-all-unsup").is_empty());
        assert_eq!(
            eff("bool-mapped"),
            vec![Effort::Off, Effort::Low, Effort::Max]
        );
        assert_eq!(
            eff("dup-order"),
            vec![Effort::Off, Effort::Low, Effort::High]
        );

        let raw = config.registered_models();
        let expanded = config.with_efforts().registered_models();
        assert_eq!(raw, expanded);
        for entry in &raw {
            assert_eq!(config.model_effort(&entry.id), entry.effort);
            assert_eq!(config.with_efforts().model_effort(&entry.id), entry.effort);
        }
        assert_eq!(config.model_effort("alpha/missing"), None);
        assert_eq!(config.model_effort("plain"), None);

        let by_id = |model: &str| raw.iter().find(|m| m.model == model).unwrap();
        assert!(!by_id("only-off-left").thinking);
        assert_eq!(by_id("only-off-left").efforts, vec!["off"]);
        assert!(!by_id("all-unsupported").thinking);
        assert!(by_id("all-unsupported").efforts.is_empty());
        assert!(by_id("enabled-all-unsup").thinking);
        assert!(by_id("enabled-all-unsup").efforts.is_empty());
        assert!(!by_id("disabled").thinking);
        assert!(by_id("disabled").efforts.is_empty());
        assert!(!by_id("disabled-budget").thinking);
        assert_eq!(by_id("disabled-budget").effort, None);
        assert!(by_id("disabled-budget").efforts.is_empty());
        assert!(!by_id("auto-only-off").thinking);
        assert_eq!(by_id("auto-only-off").efforts, vec!["off"]);
        assert!(!by_id("auto-all-unsup").thinking);
        assert!(by_id("auto-all-unsup").efforts.is_empty());
        assert!(!by_id("def-unsup-list").thinking);
        assert_eq!(by_id("def-unsup-list").effort, None);
        assert_eq!(by_id("def-unsup-list").efforts, vec!["off"]);
        assert!(!by_id("def-unsup-nolist").thinking);
        assert_eq!(by_id("def-unsup-nolist").effort, None);
        assert_eq!(by_id("from-preset").effort.as_deref(), Some("high"));
        assert_eq!(by_id("from-preset-unsup").effort.as_deref(), Some("low"));

        let disabled_json = serde_json::to_value(by_id("disabled")).unwrap();
        assert_eq!(
            disabled_json.as_object().unwrap().get("efforts"),
            Some(&serde_json::json!([]))
        );

        assert_eq!(Config::parse_effort("  HIGH \n").unwrap(), Effort::High);
        assert_eq!(Config::parse_effort("off").unwrap(), Effort::Off);
        for empty in ["", "   ", "\t\n"] {
            assert_eq!(
                Config::parse_effort(empty).unwrap_err().to_string(),
                "Thinking effort must be non-empty or omitted to inherit"
            );
        }
        assert_eq!(
            Config::parse_effort(" turbo ").unwrap_err().to_string(),
            "Unknown thinking effort 'turbo'. Valid values: off, minimal, low, medium, high, xhigh, max."
        );

        assert!(
            config
                .validate_effort("alpha", "from-preset", Effort::Off)
                .is_ok()
        );
        assert!(
            config
                .validate_effort("alpha", "from-preset", Effort::Low)
                .is_ok()
        );
        assert!(
            config
                .validate_effort("alpha", "from-preset", Effort::High)
                .is_ok()
        );
        assert_eq!(
            config
                .validate_effort("alpha", "from-preset", Effort::Max)
                .unwrap_err()
                .to_string(),
            "Thinking effort 'max' is not supported for 'alpha/from-preset'. Supported values: off, low, high."
        );
        assert_eq!(
            config
                .validate_effort("alpha", "disabled", Effort::Off)
                .unwrap_err()
                .to_string(),
            "Thinking effort is not supported for 'alpha/disabled'."
        );
        assert_eq!(
            config
                .validate_effort("alpha", "empty", Effort::Low)
                .unwrap_err()
                .to_string(),
            "Thinking effort is not supported for 'alpha/empty'."
        );
        assert_eq!(
            config
                .validate_effort("alpha", "override-list", Effort::Off)
                .unwrap_err()
                .to_string(),
            "Thinking effort 'off' is not supported for 'alpha/override-list'. Supported values: low, high."
        );
    }

    #[test]
    fn memory_enabled_persists_and_session_memory_stays_out_of_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Config::default().memory_enabled);

        let off = SettingId::MemoryEnabled.parse_input("off").unwrap();
        let saved = Config::save_setting(&path, off).unwrap();
        assert!(!saved.memory_enabled);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("memory_enabled = false"), "{text}");

        // Session-only setting cannot be saved to config.toml.
        let session_on = SettingId::SessionMemory.parse_input("on").unwrap();
        assert!(Config::save_setting(&path, session_on).is_err());

        // Detail notes reflect effective global state when session override is unset.
        let global_off_ctx = SettingContext {
            context_window: None,
            session_memory: None,
        };
        assert!(
            saved
                .setting_detail_note(SettingId::SessionMemory, global_off_ctx)
                .contains("Effective: Off (from global)")
        );
        let override_ctx = SettingContext {
            context_window: None,
            session_memory: Some(true),
        };
        assert!(
            saved
                .setting_detail_note(SettingId::SessionMemory, override_ctx)
                .contains("Overrides global for this session")
        );

        // Resetting MemoryEnabled to On removes the key from config.toml.
        let on = SettingId::MemoryEnabled.parse_input("on").unwrap();
        let restored = Config::save_setting(&path, on).unwrap();
        assert!(restored.memory_enabled);
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("memory_enabled")
        );
    }
}
