use super::{Config, SETTINGS, SettingId, SettingPatch, SettingSpec};
use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

const MODELS_HELP: &str = "Usage:
  nexi models

List enabled models in config.toml. A star marks the default. Use the ID
with --model and a supported thinking level with --effort.

Options:
  -h, --help    Show this help.";

const CONFIG_HELP: &str = "Usage:
  nexi config [list]
  nexi config get KEY
  nexi config set KEY VALUE
  nexi config unset KEY

Read or change global preferences. List shows the available keys and their
current values. Unset restores the built-in default. Use the interactive
/provider command to manage credentials, endpoints, and provider settings.

Options:
  -h, --help    Show this help.

Examples:
  nexi config set default_model provider/model
  nexi config set scroll_lines 5
  nexi config unset scroll_lines";

fn load() -> Result<(Config, PathBuf)> {
    // TOML error chains can contain the original line, including credentials.
    let (config, path) = Config::load_default().map_err(|_| {
        anyhow::anyhow!("Could not read config.toml. Check its permissions and syntax.")
    })?;
    Ok((config.unwrap_or_default(), path))
}

pub(crate) fn models(args: &[String]) -> Result<String> {
    if matches!(args, [flag] if matches!(flag.as_str(), "-h" | "--help")) {
        return Ok(MODELS_HELP.into());
    }
    ensure!(args.is_empty(), "Usage: nexi models");
    let (config, _) = load()?;
    let mut lines = Vec::new();
    for model in config.registered_models() {
        let marker = if config.default_model == model.id {
            '*'
        } else {
            ' '
        };
        let mut line = format!(
            "{marker} {}",
            crate::chat::clean(&model.id).replace('\n', " ")
        );
        if !model.available {
            line.push_str(" (unavailable)");
        }
        if !model.efforts.is_empty() {
            line.push_str("  efforts: ");
            line.push_str(&model.efforts.join(", "));
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return Ok("No enabled models. Open nexi and use /provider to add one.".into());
    }
    Ok(lines.join("\n"))
}

fn settings() -> impl Iterator<Item = &'static SettingSpec> {
    SETTINGS.iter().filter(|spec| !spec.id.is_session_only())
}

fn value(config: &Config, key: &str) -> Result<String> {
    if key == "default_model" {
        return Ok(config.default_model.clone());
    }
    let id = setting_id(key)?;
    Ok(match id {
        SettingId::SubagentModel => config.subagent_model.clone().unwrap_or_default(),
        SettingId::SubagentEffort => config
            .subagent_effort
            .map_or("", |level| level.as_str())
            .into(),
        SettingId::AutoCompactThresholdPercent
            if config.model_auto_compact_threshold_percent.is_none() =>
        {
            "auto".into()
        }
        _ => config.setting_text(id),
    })
}

fn setting_id(key: &str) -> Result<SettingId> {
    settings()
        .find(|spec| spec.key == key)
        .map(|spec| spec.id)
        .context("Unknown preference. Run 'nexi config list' for supported keys.")
}

fn patch(config: &Config, id: SettingId, input: Option<&str>) -> Result<SettingPatch> {
    let Some(raw) = input else {
        return Ok(id.default_patch());
    };
    match id {
        SettingId::SubagentModel => Ok(SettingPatch::SubagentModel(Some(
            config.resolve_cli_model(raw)?.canonical,
        ))),
        SettingId::SubagentEffort => {
            let level = Config::parse_effort(raw)?;
            let model = config
                .subagent_default_model()
                .context("Set subagent_model before subagent_effort.")?;
            let (provider, id) = model.split_once('/').context("Invalid subagent model")?;
            config.validate_effort(provider, id, level)?;
            Ok(SettingPatch::SubagentEffort(Some(level)))
        }
        SettingId::MemoryEnabled if raw == "true" || raw == "false" => {
            Ok(SettingPatch::MemoryEnabled(raw == "true"))
        }
        _ => id.parse_input(raw).map_err(anyhow::Error::msg),
    }
}

pub(crate) fn preferences(args: &[String]) -> Result<String> {
    if args
        .last()
        .is_some_and(|flag| matches!(flag.as_str(), "-h" | "--help"))
    {
        return Ok(CONFIG_HELP.into());
    }
    let (mut config, path) = load()?;
    let (key, input) = match args {
        [] | [_] if args.is_empty() || args[0] == "list" => {
            let mut lines = Vec::new();
            for key in std::iter::once("default_model").chain(settings().map(|spec| spec.key)) {
                let text = value(&config, key)?;
                lines.push(format!(
                    "{key} = {}",
                    if text.is_empty() { "(unset)" } else { &text }
                ));
            }
            return Ok(lines.join("\n"));
        }
        [command, key] if command == "get" => return value(&config, key),
        [command, key] if command == "unset" => (key, None),
        [command, key, input] if command == "set" => {
            ensure!(
                !input.trim().is_empty(),
                "Use 'nexi config unset KEY' to reset a preference."
            );
            (key, Some(input.as_str()))
        }
        _ => {
            bail!("Expected list, get KEY, set KEY VALUE, or unset KEY. See 'nexi config --help'.")
        }
    };
    if key == "default_model" {
        config.default_model = match input {
            Some(name) => config.resolve_cli_model(name)?.canonical,
            None => String::new(),
        };
        if path.exists() {
            config.save_choice(&path, None)?;
        }
    } else {
        let update = patch(&config, setting_id(key)?, input)?;
        config = Config::save_setting(&path, update)?;
    }
    let text = value(&config, key)?;
    Ok(format!(
        "{key} = {}",
        if text.is_empty() { "(unset)" } else { &text }
    ))
}
