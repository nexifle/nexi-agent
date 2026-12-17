// Acceptance tests for behaviour B1 (`model_config_schema`), ticket
// `/tmp/nexi-ticket-stages-3-6.md` §2.
//
// Delegation envelope:
// {
//   "from": "TEST_DESIGNER",
//   "to": "LEAD",
//   "action_type": "COMPLETION",
//   "signal": "cases_written",
//   "behaviour_scope": "B1 model_config_schema",
//   "context_and_artifacts": "/tmp/nexi-artifacts/b1/test-designer.md",
//   "constraints": "owns src/cases_b1.rs and the cases_b1 include line in src/main.rs only"
// }
//
// This module is included with `#[cfg(test)] mod cases_b1;`, so it holds plain
// `#[test]` functions. Every filesystem test uses `tempfile::tempdir()`; the
// request-wiring tests use a loopback `tiny_http` server, exactly like the
// existing tests in `src/llm.rs`. No wall clock, no randomness, no network.

use crate::config::{
    Advanced, Budget, Capabilities, Compatibility, Config, Effort, EffortValue, Modality,
    ModelSettings, Pricing, Provider, RequestFormat, Thinking, Tristate,
};
use crate::llm::{Api, Llm, Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, num::NonZeroU64, time::Duration};
use tiny_http::{Response, Server};

const CUSTOM_PATH: &str = "thinking.budget_tokens";

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).expect("test value is non-zero")
}

/// Settings that populate every field of the B1 schema.
fn full_settings(name: &str, budget: Budget, format: RequestFormat) -> ModelSettings {
    ModelSettings {
        preset: None,
        display_name: Some(name.to_owned()),
        description: Some("Fast, cheap and widely supported".to_owned()),
        enabled: Some(true),
        api: Some(Api::Responses),
        max_input_tokens: Some(nz(900_000)),
        max_output_tokens: Some(nz(32_000)),
        default_output_tokens: Some(nz(4_096)),
        context_window: Some(nz(1_047_576)),
        reasoning_effort: Some("medium".to_owned()),
        input_modalities: Some(vec![Modality::Text, Modality::Image, Modality::File]),
        output_modalities: Some(vec![Modality::Text, Modality::Audio]),
        thinking: Some(Thinking {
            support: Some(Tristate::Enabled),
            default_effort: Some(Effort::Medium),
            efforts: Some(Effort::ALL.to_vec()),
            format: Some(format),
            budget: Some(budget),
            mapping: BTreeMap::from([
                (Effort::Low, EffortValue::Tokens(2_048)),
                (
                    Effort::Medium,
                    EffortValue::String("medium-plus".to_owned()),
                ),
                (Effort::High, EffortValue::Bool(true)),
                (Effort::XHigh, EffortValue::Omit),
                (Effort::Max, EffortValue::Unsupported),
            ]),
        }),
        capabilities: Some(Capabilities {
            tool_calling: Some(Tristate::Enabled),
            parallel_tool_calls: Some(Tristate::Disabled),
            streaming: Some(Tristate::Auto),
            structured_output: Some(Tristate::Enabled),
            system_message: Some(Tristate::Auto),
            prompt_caching: Some(Tristate::Disabled),
        }),
        pricing: Some(Pricing {
            input_per_million: Some(2.5),
            output_per_million: Some(10.0),
            cache_read_per_million: Some(0.25),
            cache_write_per_million: Some(1.25),
        }),
        advanced: Some(Advanced {
            temperature: Some(0.5),
            top_p: Some(0.25),
            max_retries: Some(3),
            request_timeout_secs: Some(120),
            headers: BTreeMap::from([("X-Trace".to_owned(), "on".to_owned())]),
            extra_params: BTreeMap::from([
                (
                    "verbosity".to_owned(),
                    toml::Value::String("low".to_owned()),
                ),
                ("probe".to_owned(), toml::Value::Integer(7)),
                ("ratio".to_owned(), toml::Value::Float(0.5)),
                ("flag".to_owned(), toml::Value::Boolean(true)),
            ]),
            compatibility: Some(Compatibility {
                max_tokens_field: Some(Tristate::Enabled),
                json_mode: Some(Tristate::Disabled),
                omit_empty_system: Some(Tristate::Auto),
            }),
        }),
    }
}

/// Two models, every new field populated on the first one and the second one
/// covering `Budget::Auto` plus `RequestFormat::ThinkingBudget`.
fn full_config() -> Config {
    let mut alt = full_settings("GPT Alt", Budget::Auto, RequestFormat::ThinkingBudget);
    alt.description = None;
    Config {
        default_model: "openai/gpt-4.1-mini".to_owned(),
        providers: BTreeMap::from([(
            "openai".to_owned(),
            Provider {
                name: Some("OpenAI".to_owned()),
                api: Api::Responses,
                base_url: "https://api.openai.com/v1".to_owned(),
                api_key: Some("sk-test-placeholder".to_owned()),
                api_key_env: None,
                models: vec!["gpt-4.1-mini".to_owned(), "gpt-alt".to_owned()],
                headers: BTreeMap::from([("X-Provider".to_owned(), "openai".to_owned())]),
                settings: BTreeMap::from([
                    (
                        "gpt-4.1-mini".to_owned(),
                        full_settings(
                            "GPT 4.1 Mini",
                            Budget::Fixed(nz(8_192)),
                            RequestFormat::Custom(CUSTOM_PATH.to_owned()),
                        ),
                    ),
                    ("gpt-alt".to_owned(), alt),
                ]),
            },
        )]),
        ..Config::default()
    }
}

/// Parses a test configuration, failing loudly with the TOML text.
fn config_from(text: &str) -> Config {
    toml::from_str(text).unwrap_or_else(|error| panic!("invalid test TOML: {error}\n{text}"))
}

/// A valid configuration with one provider `acme` (`m1`, `m2` registered) and
/// `default_model = "acme/m1"`, extended by `tail`.
fn config_with(tail: &str) -> Config {
    config_from(&format!(
        "default_model = \"acme/m1\"\n\n[providers.acme]\n\
         api = \"chat-completions\"\n\
         base_url = \"https://api.example.com/v1\"\n\
         api_key_env = \"ACME_API_KEY\"\n\
         models = [\"m1\", \"m2\"]\n{tail}"
    ))
}

/// Asserts that `config` is rejected and returns the message. Every message must
/// be a short non-empty sentence that names the offender: `needles` lists the
/// spellings that count as "named".
fn rejected(config: &Config, needles: &[&str]) -> String {
    let error = config.validate().expect_err("expected a validation error");
    let message = error.to_string();
    assert!(!message.trim().is_empty(), "empty validation message");
    assert!(!message.contains("Some("), "debug output leaked: {message}");
    assert!(
        needles.iter().any(|needle| message.contains(needle)),
        "message {message:?} should mention one of {needles:?}"
    );
    const ENGLISH: [&str; 18] = [
        "model",
        "Model",
        "provider",
        "Provider",
        "invalid",
        "Invalid",
        "must",
        "cannot",
        "not",
        "unknown",
        "empty",
        "duplicate",
        "exceed",
        "allowed",
        "valid",
        "between",
        "only",
        "no ",
    ];
    assert!(
        ENGLISH.iter().any(|word| message.contains(word)),
        "message is not a short English sentence: {message:?}"
    );
    message
}

#[derive(Deserialize, Serialize)]
struct EffortValueHolder {
    value: EffortValue,
}

#[derive(Deserialize, Serialize)]
struct FormatHolder {
    format: RequestFormat,
}

fn read_effort_value(document: &str) -> EffortValue {
    toml::from_str::<EffortValueHolder>(document)
        .unwrap_or_else(|error| panic!("rejected {document}: {error}"))
        .value
}

fn parse_effort_value(literal: &str) -> EffortValue {
    read_effort_value(&format!("value = {literal}"))
}

fn draw_effort_value(value: &EffortValue) -> String {
    toml::to_string(&EffortValueHolder {
        value: value.clone(),
    })
    .expect("effort value serializes")
}

// C26 — B1.1/B1.2 · acceptance criteria: a TOML round-trip proves
// serialize -> parse -> equal for a config using every new field.
#[test]
fn b1_full_config_round_trips_through_toml() {
    let config = full_config();
    let text = toml::to_string(&config).expect("the full config serializes");
    let parsed: Config = toml::from_str(&text).expect("the full config parses back");
    assert_eq!(parsed, config, "round trip changed the config:\n{text}");
    assert_eq!(
        toml::to_string(&parsed).expect("the parsed config serializes"),
        text,
        "serialization is not stable"
    );
    assert!(!text.contains("Some("), "debug output leaked:\n{text}");
    for section in [
        "display_name",
        "description",
        "enabled",
        "input_modalities",
        "output_modalities",
        "thinking",
        "mapping",
        "capabilities",
        "pricing",
        "advanced",
        "compatibility",
        "extra_params",
    ] {
        assert!(text.contains(section), "missing {section} in:\n{text}");
    }
    let (provider, model) = config.select(None).expect("default resolves");
    assert!(matches!(provider.api, Api::Responses));
    assert_eq!(model, "gpt-4.1-mini");
    assert_eq!(
        config
            .model_settings("openai", "gpt-4.1-mini")
            .expect("settings recorded")
            .thinking
            .as_ref()
            .expect("thinking recorded")
            .format,
        Some(RequestFormat::Custom(CUSTOM_PATH.to_owned()))
    );
    config.validate().expect("the full config is valid");
}

// C27 — B1.2 · EffortValue keeps its TOML type: bool, integer or string.
#[test]
fn b1_effort_value_serde_table_and_labels() {
    // `String("omit")` and `String("unsupported")` are not expressible: those
    // two spellings always come back as `Omit`/`Unsupported` (documented
    // limitation in the ticket).
    let table: [(&str, EffortValue); 6] = [
        ("true", EffortValue::Bool(true)),
        ("false", EffortValue::Bool(false)),
        ("4096", EffortValue::Tokens(4_096)),
        ("\"omit\"", EffortValue::Omit),
        ("\"unsupported\"", EffortValue::Unsupported),
        ("\"high\"", EffortValue::String("high".to_owned())),
    ];
    for (literal, expected) in table {
        let parsed = parse_effort_value(literal);
        assert_eq!(parsed, expected, "parsing {literal}");
        let drawn = draw_effort_value(&expected);
        assert_eq!(drawn.trim(), format!("value = {literal}"));
        assert_eq!(
            read_effort_value(&drawn),
            expected,
            "round trip of {literal}"
        );
    }
    assert_eq!(EffortValue::Omit.label(), "Omit");
    assert_eq!(EffortValue::Unsupported.label(), "Unsupported");
    assert_eq!(EffortValue::Tokens(4_096).label(), "4096");
    assert_eq!(EffortValue::Bool(true).label(), "true");
    assert_eq!(EffortValue::Bool(false).label(), "false");
    assert_eq!(EffortValue::String("high".to_owned()).label(), "high");
}

// C28 — B1.2 · Effort and Tristate enumerations.
#[test]
fn b1_effort_and_tristate_enumerations_follow_the_contract() {
    let spellings: Vec<String> = Effort::ALL
        .iter()
        .map(|effort| effort.as_str().to_owned())
        .collect();
    assert_eq!(spellings.join(","), "off,minimal,low,medium,high,xhigh,max");
    for (index, effort) in Effort::ALL.iter().enumerate() {
        let spelled = effort.as_str();
        assert_eq!(effort.ordinal() as usize, index, "{spelled}");
        assert_eq!(Effort::parse(spelled), Some(*effort));
        assert_eq!(
            Effort::parse(&spelled.to_ascii_uppercase()),
            Some(*effort),
            "parsing is case-insensitive"
        );
        assert_eq!(
            serde_json::to_string(effort).expect("effort serializes"),
            format!("\"{spelled}\"")
        );
        assert!(!effort.label().is_empty(), "{spelled} has no label");
    }
    assert_eq!(Effort::parse("none"), None);
    assert!(Tristate::Auto.resolve(), "Auto means on");
    assert!(Tristate::Enabled.resolve());
    assert!(!Tristate::Disabled.resolve());
    for (tristate, spelling) in [
        (Tristate::Auto, "auto"),
        (Tristate::Enabled, "enabled"),
        (Tristate::Disabled, "disabled"),
    ] {
        let document = format!("\"{spelling}\"");
        assert_eq!(
            serde_json::to_string(&tristate).expect("tristate serializes"),
            document
        );
        assert_eq!(
            serde_json::from_str::<Tristate>(&document).expect("tristate parses"),
            tristate
        );
    }
}

// C29 — B1.2 · RequestFormat spellings, including the custom dotted path.
#[test]
fn b1_request_format_spelling_and_custom_path_round_trip() {
    // `Custom(path)` is written as the plain string `custom:<dotted.path>` so it
    // stays a scalar in TOML; the externally tagged `{ custom = "..." }` form is
    // also accepted for hand written configuration.
    for (format, spelling) in [
        (RequestFormat::Auto, "auto"),
        (RequestFormat::ReasoningEffort, "reasoning-effort"),
        (
            RequestFormat::ReasoningEffortNested,
            "reasoning-effort-nested",
        ),
        (RequestFormat::ThinkingBudget, "thinking-budget"),
    ] {
        assert_eq!(
            serde_json::to_string(&format).expect("format serializes"),
            format!("\"{spelling}\"")
        );
        assert_eq!(RequestFormat::parse(spelling), Some(format.clone()));
        let document = format!("format = \"{spelling}\"");
        let parsed: FormatHolder = toml::from_str(&document)
            .unwrap_or_else(|error| panic!("rejected {document}: {error}"));
        assert_eq!(parsed.format, format);
    }
    let custom = RequestFormat::Custom(CUSTOM_PATH.to_owned());
    assert_eq!(
        serde_json::to_string(&custom).expect("custom serializes"),
        "\"custom:thinking.budget_tokens\""
    );
    assert_eq!(custom.as_str(), CUSTOM_PATH);
    let text = toml::to_string(&FormatHolder {
        format: custom.clone(),
    })
    .expect("custom format serializes");
    assert!(text.contains("custom:thinking.budget_tokens"), "{text}");
    let parsed: FormatHolder = toml::from_str(&text).expect("custom format parses back");
    assert_eq!(parsed.format, custom);
    let tagged: FormatHolder =
        toml::from_str(&format!("format = {{ custom = \"{CUSTOM_PATH}\" }}"))
            .expect("the tagged form parses");
    assert_eq!(tagged.format, custom);
    assert_eq!(RequestFormat::parse("custom:"), None, "empty path rejected");
    assert_eq!(RequestFormat::parse("bogus"), None);
}

// C30 — B1.2 · Modality spellings and the Budget scalar shape.
#[test]
fn b1_modality_and_budget_serde() {
    for (modality, spelling) in [
        (Modality::Text, "text"),
        (Modality::Image, "image"),
        (Modality::Audio, "audio"),
        (Modality::Video, "video"),
        (Modality::File, "file"),
    ] {
        let document = format!("\"{spelling}\"");
        assert_eq!(
            serde_json::to_string(&modality).expect("modality serializes"),
            document
        );
        assert_eq!(
            serde_json::from_str::<Modality>(&document).expect("modality parses"),
            modality
        );
    }
    assert_eq!(
        serde_json::to_string(&Budget::Auto).expect("auto serializes"),
        "\"auto\""
    );
    assert_eq!(
        serde_json::to_string(&Budget::Fixed(nz(8_192))).expect("fixed serializes"),
        "8192"
    );
    assert_eq!(
        serde_json::from_str::<Budget>("8192").expect("fixed parses"),
        Budget::Fixed(nz(8_192))
    );
    assert!(serde_json::from_str::<Budget>("0").is_err(), "zero budget");
    assert_eq!(Budget::Auto.tokens(), None);
    assert_eq!(Budget::Fixed(nz(8_192)).tokens(), Some(8_192));
    let settings = ModelSettings {
        input_modalities: Some(vec![Modality::Text, Modality::Image]),
        output_modalities: Some(vec![Modality::Text]),
        thinking: Some(Thinking {
            budget: Some(Budget::Auto),
            ..Thinking::default()
        }),
        ..ModelSettings::default()
    };
    let text = toml::to_string(&settings).expect("settings serialize");
    assert_eq!(
        toml::from_str::<ModelSettings>(&text).expect("settings parse back"),
        settings
    );
}

// C31 — acceptance criteria: the shipped example still parses, selects and
// validates (back-compat with the pre-B1 schema).
#[test]
fn b1_example_config_parses_selects_and_validates() {
    let config = config_from(include_str!("../config.example.toml"));
    assert!(
        !config.default_model.trim().is_empty(),
        "the example needs a default model"
    );
    assert_eq!(config.default_model, "openai/gpt-4.1-mini");
    let (provider, model) = config.select(None).expect("the example default resolves");
    assert!(matches!(provider.api, Api::Responses));
    assert_eq!(model, "gpt-4.1-mini");
    assert_eq!(config.providers.len(), 2);
    for (key, provider) in &config.providers {
        assert!(!provider.models.is_empty(), "{key} has no models");
        assert!(!provider.base_url.is_empty(), "{key} has no base_url");
    }
    let window = config
        .effective_model_settings("openai", "gpt-4.1-mini")
        .and_then(|settings| settings.context_window)
        .expect("the example records a context window");
    assert_eq!(window.get(), 1_047_576);
    config
        .validate()
        .expect("every provider of the example validates");
}

// C32 — B1.3 · a plain config, an empty config and the full config are valid.
#[test]
fn b1_validate_accepts_minimal_and_complete_configs() {
    Config::default()
        .validate()
        .expect("an empty config is valid");
    config_with("")
        .validate()
        .expect("a plain single-provider config is valid");
    full_config().validate().expect("the full config is valid");
}

// C33 — B1.3 · provider keys are lowercase slugs without edge dashes.
#[test]
fn b1_validate_rejects_bad_provider_keys() {
    for key in ["Acme", "acme_eu", "-acme", "acme-"] {
        let text = format!(
            "default_model = \"{key}/m1\"\n\n[providers.\"{key}\"]\n\
             api = \"chat-completions\"\nbase_url = \"https://api.example.com/v1\"\n\
             models = [\"m1\"]\n"
        );
        let config = config_from(&text);
        assert!(
            config.select(None).is_ok(),
            "{key} must still resolve, so only the slug rule fires"
        );
        rejected(&config, &[key, "slug"]);
    }
    config_with("").validate().expect("a lowercase slug passes");
}

// C34 — B1.3 · every base_url passes `validate_base_url`.
#[test]
fn b1_validate_rejects_invalid_base_url() {
    for url in [
        "ftp://example.com/v1",
        "not a url",
        "https://api.example.com/v1?token=1",
        "https://api.example.com/v1#frag",
        "",
    ] {
        let text = format!(
            "default_model = \"acme/m1\"\n\n[providers.acme]\n\
             api = \"chat-completions\"\nbase_url = \"{url}\"\nmodels = [\"m1\"]\n"
        );
        rejected(&config_from(&text), &["base_url", "acme"]);
    }
    config_with("").validate().expect("a valid base_url passes");
}

// C35 — B1.3 · never both key sources, and api_key_env is a valid name.
#[test]
fn b1_validate_rejects_two_key_sources_and_bad_env_names() {
    let both = config_from(
        "default_model = \"acme/m1\"\n\n[providers.acme]\napi = \"chat-completions\"\n\
         base_url = \"https://api.example.com/v1\"\napi_key = \"sk-test-placeholder\"\n\
         api_key_env = \"ACME_API_KEY\"\nmodels = [\"m1\"]\n",
    );
    let message = rejected(&both, &["acme", "api_key"]);
    assert!(message.contains("both"), "{message}");
    for name in ["1ACME", "ACME-KEY", "ACME KEY", ""] {
        let text = format!(
            "default_model = \"acme/m1\"\n\n[providers.acme]\n\
             api = \"chat-completions\"\nbase_url = \"https://api.example.com/v1\"\n\
             api_key_env = \"{name}\"\nmodels = [\"m1\"]\n"
        );
        rejected(&config_from(&text), &["acme", "api_key_env", "environment"]);
    }
    config_with("")
        .validate()
        .expect("a valid environment variable name passes");
}

// C36 — B1.3 · model ids are trimmed, non-empty, whitespace-free and unique.
#[test]
fn b1_validate_rejects_bad_model_ids() {
    for models in [
        "models = [\"m1\", \"\"]",
        "models = [\"m1\", \"   \"]",
        "models = [\"m1\", \"m 2\"]",
        "models = [\"m1\", \"m1\"]",
    ] {
        let text = format!(
            "default_model = \"acme/m1\"\n\n[providers.acme]\n\
             api = \"chat-completions\"\nbase_url = \"https://api.example.com/v1\"\n\
             {models}\n"
        );
        let config = config_from(&text);
        assert!(
            config.select(None).is_ok(),
            "{models} must still resolve, so only the id rule fires"
        );
        rejected(&config, &["acme", "model"]);
    }
}

// C37 — B1.3 · settings keys are a subset of models.
#[test]
fn b1_validate_rejects_settings_for_unregistered_model() {
    let config = config_with("\n[providers.acme.settings.m3]\ncontext_window = 1000\n");
    let message = rejected(&config, &["m3"]);
    assert!(message.contains("acme"), "{message}");
}

// C38 — B1.3 · token limits must not contradict each other.
#[test]
fn b1_validate_rejects_token_limit_contradictions() {
    for (fragment, needle) in [
        (
            "max_input_tokens = 200000\ncontext_window = 100000",
            "max_input_tokens",
        ),
        (
            "max_output_tokens = 200000\ncontext_window = 100000",
            "max_output_tokens",
        ),
        (
            "default_output_tokens = 5000\nmax_output_tokens = 1000",
            "default_output_tokens",
        ),
    ] {
        let config = config_with(&format!("\n[providers.acme.settings.m1]\n{fragment}\n"));
        rejected(&config, &[needle, "m1"]);
    }
    config_with(
        "\n[providers.acme.settings.m1]\ncontext_window = 2000\nmax_input_tokens = 1000\n\
         max_output_tokens = 500\ndefault_output_tokens = 200\n",
    )
    .validate()
    .expect("limits inside the window are valid");
}

// C39 — B1.3 · efforts and mapping keys stay inside `thinking.efforts`.
#[test]
fn b1_validate_rejects_effort_outside_supported_list() {
    let bad_default = config_with(
        "\n[providers.acme.settings.m1.thinking]\ndefault_effort = \"max\"\n\
         efforts = [\"low\", \"medium\"]\n",
    );
    rejected(&bad_default, &["default_effort", "max"]);
    let bad_mapping = config_with(
        "\n[providers.acme.settings.m1.thinking]\nefforts = [\"low\"]\n\n\
         [providers.acme.settings.m1.thinking.mapping]\nhigh = 4096\n",
    );
    rejected(&bad_mapping, &["mapping", "high"]);
    config_with(
        "\n[providers.acme.settings.m1.thinking]\ndefault_effort = \"medium\"\n\
         efforts = [\"low\", \"medium\"]\n\n\
         [providers.acme.settings.m1.thinking.mapping]\nmedium = 4096\n",
    )
    .validate()
    .expect("efforts and mapping agree");
}

// C40 — B1.3 · temperature is 0.0..=2.0 and top_p is 0.0..=1.0.
#[test]
fn b1_validate_rejects_out_of_range_sampling() {
    for (fragment, needle) in [
        ("temperature = 2.5", "temperature"),
        ("temperature = -0.5", "temperature"),
        ("top_p = 1.5", "top_p"),
        ("top_p = -0.1", "top_p"),
    ] {
        let config = config_with(&format!(
            "\n[providers.acme.settings.m1.advanced]\n{fragment}\n"
        ));
        rejected(&config, &[needle]);
    }
    config_with("\n[providers.acme.settings.m1.advanced]\ntemperature = 2.0\ntop_p = 1.0\n")
        .validate()
        .expect("the range edges are inclusive");
}

// C41 — B1.3 · prices are finite and non-negative.
#[test]
fn b1_validate_rejects_negative_or_non_finite_pricing() {
    let negative =
        config_with("\n[providers.acme.settings.m1.pricing]\ninput_per_million = -1.0\n");
    rejected(&negative, &["pricing", "input_per_million"]);
    let mut unstable =
        config_with("\n[providers.acme.settings.m1.pricing]\noutput_per_million = 1.0\n");
    for value in [f64::INFINITY, f64::NAN] {
        unstable
            .model_settings_mut("acme", "m1")
            .pricing
            .as_mut()
            .expect("pricing recorded")
            .output_per_million = Some(value);
        rejected(&unstable, &["pricing", "output_per_million"]);
    }
    config_with("\n[providers.acme.settings.m1.pricing]\ninput_per_million = 0.0\noutput_per_million = 2.5\n")
        .validate()
        .expect("zero and positive prices are valid");
}

// C42 — B1.3 · a non-empty default_model must resolve; an empty one means
// local mode and is valid in every situation (HOST rule 3, B2).
#[test]
fn b1_validate_rejects_unresolvable_default_model() {
    let unresolved = config_from(
        "default_model = \"acme/missing\"\n\n[providers.acme]\n\
         api = \"chat-completions\"\nbase_url = \"https://api.example.com/v1\"\n\
         models = [\"m1\"]\n",
    );
    rejected(&unresolved, &["default_model", "missing"]);
    let unknown_provider = config_from(
        "default_model = \"ghost/m1\"\n\n[providers.acme]\n\
         api = \"chat-completions\"\nbase_url = \"https://api.example.com/v1\"\n\
         models = [\"m1\"]\n",
    );
    rejected(&unknown_provider, &["default_model", "ghost"]);
    // An empty `default_model` with providers present is valid: the app opens
    // in local mode instead of failing to start.
    let empty_with_providers = config_from(
        "[providers.acme]\napi = \"chat-completions\"\n\
         base_url = \"https://api.example.com/v1\"\nmodels = [\"m1\"]\n",
    );
    assert!(
        empty_with_providers.default_model.is_empty(),
        "the fixture has no default model"
    );
    empty_with_providers
        .validate()
        .expect("an empty default_model means local mode");
    let stranded = config_from("default_model = \"acme/m1\"\n");
    rejected(&stranded, &["default_model"]);
    Config::default()
        .validate()
        .expect("an empty config needs no default model");
}

// C43 — B1.4 · model_settings reads and model_settings_mut inserts.
#[test]
fn b1_model_settings_helpers_report_absent_and_insert() {
    let mut config = config_with("\n[providers.acme.settings.m1]\ndisplay_name = \"Acme One\"\n");
    assert!(config.model_settings("acme", "m2").is_none());
    assert!(config.model_settings("ghost", "m1").is_none());
    assert!(config.model_settings("acme", "m1").is_some());
    let settings = config.model_settings_mut("acme", "m2");
    assert!(
        settings.reasoning_effort.is_none(),
        "a fresh entry is empty"
    );
    settings.reasoning_effort = Some("low".to_owned());
    assert_eq!(
        config
            .model_settings("acme", "m2")
            .and_then(|settings| settings.reasoning_effort.as_deref()),
        Some("low")
    );
    config.model_settings_mut("acme", "m2").enabled = Some(false);
    let stored = config.model_settings("acme", "m2").expect("entry stored");
    assert_eq!(stored.enabled, Some(false));
    assert_eq!(stored.reasoning_effort.as_deref(), Some("low"));
    assert!(
        config
            .model_settings("acme", "m1")
            .expect("m1 kept")
            .reasoning_effort
            .is_none(),
        "editing one model must not touch another"
    );
    config
        .validate()
        .expect("settings for a registered model keep the config valid");
}

// C44 — B1.4 · model_label prefers the display name, set_default_model formats
// `provider/model`.
#[test]
fn b1_model_label_prefers_display_name_and_set_default_formats() {
    let mut config = config_with("\n[providers.acme.settings.m1]\ndisplay_name = \"Acme One\"\n");
    assert_eq!(config.model_label("acme", "m1"), "Acme One");
    assert_eq!(config.model_label("acme", "m2"), "m2");
    assert_eq!(config.model_label("acme", "unknown"), "unknown");
    config.model_settings_mut("acme", "m2").display_name = Some("   ".to_owned());
    assert_eq!(
        config.model_label("acme", "m2"),
        "m2",
        "a blank display name falls back to the id"
    );
    config.set_default_model("acme", "m2");
    assert_eq!(config.default_model, "acme/m2");
    assert_eq!(
        config.select(None).expect("the new default resolves").1,
        "m2"
    );
    config.set_default_model("acme", "openai/gpt-4.1");
    assert_eq!(
        config.default_model, "acme/openai/gpt-4.1",
        "model ids keep their slash"
    );
}

// C45 — B1.4 · remove_model drops models and settings, then repairs or clears
// default_model with the provider-delete rule.
#[test]
fn b1_remove_model_repairs_or_keeps_the_default() {
    // The default is removed while another model remains: repaired to the first
    // remaining model.
    let mut config = config_with("\n[providers.acme.settings.m1]\ncontext_window = 1000\n");
    config.set_default_model("acme", "m1");
    config.remove_model("acme", "m1");
    assert_eq!(config.providers["acme"].models, vec!["m2".to_owned()]);
    assert!(
        config.model_settings("acme", "m1").is_none(),
        "the settings entry goes too"
    );
    assert_eq!(config.default_model, "acme/m2");
    config.validate().expect("the repaired config is valid");

    // A model that is not the default leaves default_model untouched.
    let mut config = config_with("");
    config.set_default_model("acme", "m2");
    config.remove_model("acme", "m1");
    assert_eq!(config.default_model, "acme/m2");
    assert_eq!(config.providers["acme"].models, vec!["m2".to_owned()]);

    // The last model removed clears the default.
    let mut config = config_with("");
    config.set_default_model("acme", "m1");
    config.remove_model("acme", "m2");
    config.remove_model("acme", "m1");
    assert!(config.providers["acme"].models.is_empty());
    assert!(
        config.default_model.is_empty(),
        "{:?}",
        config.default_model
    );
    assert!(config.select(None).is_err());
}

// C46 — B1 · save stays atomic and private, and never leaves a temp file.
#[test]
fn b1_save_writes_private_file_without_temp_leftovers() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("config.toml");
    let config = full_config();
    config.save(&path).expect("save");
    assert!(path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the configuration stays private");
    }
    let entries: Vec<String> = std::fs::read_dir(directory.path())
        .expect("read_dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        entries,
        vec!["config.toml".to_owned()],
        "no *.tmp file is left behind"
    );
    let loaded = Config::load(&path).expect("load").expect("config on disk");
    assert_eq!(loaded, config, "the saved file reloads equal");
    config.save(&path).expect("second save");
    assert_eq!(
        std::fs::read_dir(directory.path())
            .expect("read_dir")
            .count(),
        1,
        "a second save overwrites in place"
    );
}

// ---------------------------------------------------------------------------
// B1.5 — request wiring. One real `complete()` per case against a loopback
// `tiny_http` server, exactly like the tests inside `src/llm.rs`.
// ---------------------------------------------------------------------------

/// What actually arrived on the wire.
struct Captured {
    path: String,
    body: Value,
    headers: Vec<(String, String)>,
}

/// A provider whose only registered model is `test`.
fn wiring_provider(api: Api, settings: ModelSettings) -> Provider {
    Provider {
        name: None,
        api,
        base_url: "http://127.0.0.1:1/v1/".to_owned(),
        api_key: None,
        api_key_env: None,
        models: vec!["test".to_owned()],
        headers: BTreeMap::new(),
        settings: BTreeMap::from([("test".to_owned(), settings)]),
    }
}

fn cc_reply() -> Value {
    json!({"choices":[{"message":{"content":"ok"}}]})
}

fn responses_reply() -> Value {
    json!({
        "status":"completed",
        "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]
    })
}

fn exchange(mut provider: Provider, model: &str, reply: Value) -> Captured {
    let server = Server::http("127.0.0.1:0").expect("loopback server");
    provider.base_url = format!("http://{}/v1/", server.server_addr());
    let owned = model.to_owned();
    let worker = std::thread::spawn(move || {
        Llm::new(&provider, &owned)
            .expect("Llm::new")
            .complete(&[Message::User {
                text: "hi".to_owned(),
                images: Vec::new(),
            }])
            .expect("complete")
    });
    let mut request = server
        .recv_timeout(Duration::from_secs(5))
        .expect("receiving is bounded")
        .expect("a request reached the server");
    let path = request.url().to_owned();
    let headers: Vec<(String, String)> = request
        .headers()
        .iter()
        .map(|header| {
            (
                header.field.as_str().as_str().to_ascii_lowercase(),
                header.value.as_str().to_owned(),
            )
        })
        .collect();
    let body: Value = serde_json::from_reader(request.as_reader()).expect("json body");
    request
        .respond(Response::from_string(reply.to_string()))
        .expect("respond");
    assert_eq!(
        worker.join().expect("worker panicked").text,
        "ok",
        "the mock reply is parsed"
    );
    Captured {
        path,
        body,
        headers,
    }
}

fn header_of<'a>(captured: &'a Captured, name: &str) -> Option<&'a str> {
    let name = name.to_ascii_lowercase();
    captured
        .headers
        .iter()
        .find(|(key, _)| key == &name)
        .map(|(_, value)| value.as_str())
}

// C47 — B1.5 · without a `thinking` block the body is exactly the legacy shape.
#[test]
fn b1_legacy_reasoning_effort_body_stays_unchanged() {
    let legacy = || ModelSettings {
        reasoning_effort: Some("medium".to_owned()),
        ..ModelSettings::default()
    };
    let chat = exchange(
        wiring_provider(Api::ChatCompletions, legacy()),
        "test",
        cc_reply(),
    );
    assert_eq!(chat.path, "/v1/chat/completions");
    assert_eq!(chat.body["model"], "test");
    assert_eq!(chat.body["reasoning_effort"], "medium");
    assert!(chat.body["messages"].is_array(), "{}", chat.body);
    assert!(chat.body.get("reasoning").is_none(), "{}", chat.body);
    assert!(chat.body.get("thinking").is_none(), "{}", chat.body);
    assert!(chat.body.get("max_tokens").is_none(), "{}", chat.body);
    assert!(
        chat.body.get("max_output_tokens").is_none(),
        "{}",
        chat.body
    );

    let responses = exchange(
        wiring_provider(Api::Responses, legacy()),
        "test",
        responses_reply(),
    );
    assert_eq!(responses.path, "/v1/responses");
    assert_eq!(responses.body["store"], false);
    assert_eq!(responses.body["reasoning"]["effort"], "medium");
    assert!(responses.body["input"].is_array(), "{}", responses.body);
    assert!(
        responses.body.get("reasoning_effort").is_none(),
        "{}",
        responses.body
    );
    assert!(
        responses.body.get("thinking").is_none(),
        "{}",
        responses.body
    );
    assert!(
        responses.body.get("max_output_tokens").is_none(),
        "{}",
        responses.body
    );
}

// C48 — B1.5 · ThinkingBudget, Custom(path), and the silent Omit/Unsupported.
#[test]
fn b1_thinking_budget_and_custom_path_payloads() {
    let budget = ModelSettings {
        thinking: Some(Thinking {
            support: Some(Tristate::Enabled),
            default_effort: Some(Effort::Medium),
            format: Some(RequestFormat::ThinkingBudget),
            mapping: BTreeMap::from([(Effort::Medium, EffortValue::Tokens(4_096))]),
            ..Thinking::default()
        }),
        ..ModelSettings::default()
    };
    let captured = exchange(
        wiring_provider(Api::ChatCompletions, budget),
        "test",
        cc_reply(),
    );
    assert_eq!(
        captured.body["thinking"]["budget_tokens"], 4_096,
        "{}",
        captured.body
    );

    // A custom path becomes a nested JSON object, never a flat dotted key.
    let custom = ModelSettings {
        thinking: Some(Thinking {
            default_effort: Some(Effort::High),
            format: Some(RequestFormat::Custom(
                "vendor.tuning.budget_tokens".to_owned(),
            )),
            mapping: BTreeMap::from([(Effort::High, EffortValue::Tokens(8_192))]),
            ..Thinking::default()
        }),
        ..ModelSettings::default()
    };
    let captured = exchange(
        wiring_provider(Api::ChatCompletions, custom),
        "test",
        cc_reply(),
    );
    assert_eq!(
        captured.body["vendor"]["tuning"]["budget_tokens"], 8_192,
        "{}",
        captured.body
    );
    assert!(
        captured.body.get("vendor.tuning.budget_tokens").is_none(),
        "{}",
        captured.body
    );

    // `Unsupported` and `Omit` deliberately send no thinking payload at all.
    let silent = ModelSettings {
        thinking: Some(Thinking {
            default_effort: Some(Effort::Low),
            efforts: Some(Effort::ALL.to_vec()),
            format: Some(RequestFormat::Auto),
            mapping: BTreeMap::from([(Effort::Low, EffortValue::Unsupported)]),
            ..Thinking::default()
        }),
        ..ModelSettings::default()
    };
    let captured = exchange(
        wiring_provider(Api::ChatCompletions, silent),
        "test",
        cc_reply(),
    );
    for key in ["reasoning", "reasoning_effort", "thinking"] {
        assert!(
            captured.body.get(key).is_none(),
            "{key} leaked into {}",
            captured.body
        );
    }
}

// C49 — B1.5 · default_output_tokens wins over max_output_tokens, per protocol.
#[test]
fn b1_output_limit_per_protocol() {
    let with_default = ModelSettings {
        default_output_tokens: Some(nz(256)),
        max_output_tokens: Some(nz(512)),
        context_window: Some(nz(100_000)),
        ..ModelSettings::default()
    };
    let chat = exchange(
        wiring_provider(Api::ChatCompletions, with_default.clone()),
        "test",
        cc_reply(),
    );
    assert_eq!(
        chat.body["max_tokens"], 256,
        "default_output_tokens wins: {}",
        chat.body
    );
    assert!(
        chat.body.get("max_output_tokens").is_none(),
        "{}",
        chat.body
    );
    let responses = exchange(
        wiring_provider(Api::Responses, with_default),
        "test",
        responses_reply(),
    );
    assert_eq!(
        responses.body["max_output_tokens"], 256,
        "{}",
        responses.body
    );
    assert!(
        responses.body.get("max_tokens").is_none(),
        "{}",
        responses.body
    );

    let fallback = ModelSettings {
        max_output_tokens: Some(nz(512)),
        context_window: Some(nz(100_000)),
        ..ModelSettings::default()
    };
    let chat = exchange(
        wiring_provider(Api::ChatCompletions, fallback.clone()),
        "test",
        cc_reply(),
    );
    assert_eq!(chat.body["max_tokens"], 512, "{}", chat.body);
    let responses = exchange(
        wiring_provider(Api::Responses, fallback),
        "test",
        responses_reply(),
    );
    assert_eq!(
        responses.body["max_output_tokens"], 512,
        "{}",
        responses.body
    );

    let unlimited = exchange(
        wiring_provider(Api::ChatCompletions, ModelSettings::default()),
        "test",
        cc_reply(),
    );
    assert!(
        unlimited.body.get("max_tokens").is_none(),
        "{}",
        unlimited.body
    );
}

// C50 — B1.5 · extra_params merge into the root but never touch the protocol
// keys `model`, `messages` and `stream`.
#[test]
fn b1_extra_params_merge_but_never_override_protocol_keys() {
    let settings = ModelSettings {
        capabilities: Some(Capabilities {
            streaming: Some(Tristate::Disabled),
            ..Default::default()
        }),
        advanced: Some(Advanced {
            temperature: Some(0.3),
            extra_params: BTreeMap::from([
                ("x-custom".to_owned(), toml::Value::Integer(7)),
                ("model".to_owned(), toml::Value::String("hacked".to_owned())),
                (
                    "messages".to_owned(),
                    toml::Value::String("hacked".to_owned()),
                ),
                ("stream".to_owned(), toml::Value::Boolean(true)),
            ]),
            ..Advanced::default()
        }),
        ..ModelSettings::default()
    };
    let captured = exchange(
        wiring_provider(Api::ChatCompletions, settings),
        "test",
        cc_reply(),
    );
    assert_eq!(captured.body["x-custom"], 7, "{}", captured.body);
    assert_eq!(captured.body["temperature"], 0.3, "{}", captured.body);
    assert_eq!(
        captured.body["model"], "test",
        "extra_params never rename the model"
    );
    assert!(
        captured.body["messages"].is_array(),
        "extra_params never replace the messages: {}",
        captured.body
    );
    assert_ne!(
        captured.body.get("stream"),
        Some(&json!(true)),
        "extra_params never switch streaming on: {}",
        captured.body
    );
}

// C51 — B1.5 · a per-model `api` override forces the other protocol for both the
// endpoint and the body shape.
#[test]
fn b1_per_model_api_override_switches_endpoint_and_body() {
    let to_responses = ModelSettings {
        api: Some(Api::Responses),
        ..ModelSettings::default()
    };
    let captured = exchange(
        wiring_provider(Api::ChatCompletions, to_responses),
        "test",
        responses_reply(),
    );
    assert_eq!(
        captured.path, "/v1/responses",
        "the override chooses the endpoint"
    );
    assert!(captured.body["input"].is_array(), "{}", captured.body);
    assert_eq!(captured.body["store"], false);
    assert!(captured.body.get("messages").is_none(), "{}", captured.body);

    let to_chat = ModelSettings {
        api: Some(Api::ChatCompletions),
        ..ModelSettings::default()
    };
    let captured = exchange(wiring_provider(Api::Responses, to_chat), "test", cc_reply());
    assert_eq!(captured.path, "/v1/chat/completions");
    assert!(captured.body["messages"].is_array(), "{}", captured.body);
    assert!(captured.body.get("input").is_none(), "{}", captured.body);

    // Without an override the provider protocol is inherited.
    let captured = exchange(
        wiring_provider(Api::Responses, ModelSettings::default()),
        "test",
        responses_reply(),
    );
    assert_eq!(captured.path, "/v1/responses");
}

// C52 — B1.5 · advanced.headers merge on top of the provider headers and win a
// name conflict.
#[test]
fn b1_advanced_headers_win_over_provider_headers() {
    let mut provider = wiring_provider(
        Api::ChatCompletions,
        ModelSettings {
            advanced: Some(Advanced {
                headers: BTreeMap::from([
                    ("X-Shared".to_owned(), "model".to_owned()),
                    ("X-Model-Only".to_owned(), "model-only".to_owned()),
                ]),
                ..Advanced::default()
            }),
            ..ModelSettings::default()
        },
    );
    provider.headers = BTreeMap::from([
        ("X-Shared".to_owned(), "provider".to_owned()),
        ("X-Provider-Only".to_owned(), "provider-only".to_owned()),
    ]);
    let captured = exchange(provider, "test", cc_reply());
    assert_eq!(
        header_of(&captured, "x-shared"),
        Some("model"),
        "the model side wins the conflict"
    );
    assert_eq!(
        header_of(&captured, "x-provider-only"),
        Some("provider-only")
    );
    assert_eq!(header_of(&captured, "x-model-only"), Some("model-only"));
    let shared = captured
        .headers
        .iter()
        .filter(|(key, _)| key == "x-shared")
        .count();
    assert_eq!(shared, 1, "the conflict is resolved, not duplicated");
}
