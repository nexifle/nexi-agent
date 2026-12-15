use crate::llm::Api;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub default_model: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, Provider>,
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<std::num::NonZeroU64>,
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
        "base_url tidak valid: {url}"
    );
    Ok(())
}

impl Config {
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
        let text = toml::to_string(self)?;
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
        write_atomic(&temporary, path, &text).with_context(|| path.display().to_string())?;
        Ok(())
    }

    pub fn path() -> Result<PathBuf> {
        Ok(std::env::home_dir()
            .context("HOME tidak ditemukan")?
            .join(".local/nexi-agent/config.toml"))
    }

    pub fn select<'a>(&'a self, name: Option<&'a str>) -> Result<(&'a Provider, &'a str)> {
        let name = name.unwrap_or(&self.default_model);
        let (provider, model) = name
            .split_once('/')
            .context("Gunakan format provider/model")?;
        let settings = self
            .providers
            .get(provider)
            .with_context(|| format!("Provider tidak dikenal: {provider}"))?;
        ensure!(
            !model.is_empty() && settings.models.iter().any(|id| id == model),
            "Model tidak terdaftar: {name}"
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
                },
            )]),
        }
    }

    fn full_config() -> Config {
        Config {
            default_model: "openrouter/openai/gpt-4.1".into(),
            providers: BTreeMap::from([("openrouter".to_string(), full_provider())]),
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
            "Gunakan format provider/model"
        );
        assert_eq!(
            config
                .select(Some("unknown/model"))
                .unwrap_err()
                .to_string(),
            "Provider tidak dikenal: unknown"
        );
        assert_eq!(
            config
                .select(Some("openai/unknown"))
                .unwrap_err()
                .to_string(),
            "Model tidak terdaftar: openai/unknown"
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
            assert!(
                error.contains("base_url tidak valid"),
                "{rejected}: {error}"
            );
        }
    }
}
