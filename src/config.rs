use crate::llm::Api;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{collections::HashMap, fs, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub default_model: String,
    providers: HashMap<String, Provider>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub api: Api,
    pub base_url: String,
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub settings: HashMap<String, ModelSettings>,
    models: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    pub reasoning_effort: Option<String>,
    pub context_window: Option<std::num::NonZeroU64>,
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
