//! Shared search and navigation for sessions, models and thinking effort.
use super::*;
#[cfg(test)]
use crate::config::Tristate;
use crate::config::{Effort, supports_effort};
use crate::storage::Summary;

#[derive(Clone, Debug, PartialEq)]
pub enum Selection {
    Model(String),
    Effort(Option<Effort>),
}

pub struct Choice {
    selection: Selection,
    pub detail: String,
    pub name: String,
    pub value: String,
    pub active: bool,
}

enum Source {
    Sessions(Vec<Summary>),
    Models(Vec<Choice>),
    Efforts(Vec<Choice>),
}

pub struct Picker {
    source: Source,
    pub matches: Vec<usize>,
    pub query: String,
    pub selected: usize,
    pub page: usize,
    pub error: String,
}

impl Picker {
    pub fn inline_command(&self) -> Option<&'static str> {
        match self.source {
            Source::Sessions(_) => None,
            Source::Models(_) => Some("/models"),
            Source::Efforts(_) => Some("/effort"),
        }
    }

    pub fn empty_message(&self) -> &'static str {
        match &self.source {
            Source::Models(items) if items.is_empty() => "Use /provider to enable models",
            Source::Efforts(items) if items.is_empty() => "Use /models to select a model",
            Source::Efforts(_) => "No matching efforts",
            _ => "No matching models",
        }
    }

    pub fn choice(&self, index: usize) -> Option<&Choice> {
        match &self.source {
            Source::Models(items) | Source::Efforts(items) => items.get(*self.matches.get(index)?),
            Source::Sessions(_) => None,
        }
    }

    pub fn entry(&self, index: usize) -> Option<&Summary> {
        let Source::Sessions(entries) = &self.source else {
            return None;
        };
        entries.get(*self.matches.get(index)?)
    }

    fn filter(&mut self) {
        let q = self.query.to_lowercase();
        self.matches = match &self.source {
            Source::Sessions(entries) => entries
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    s.title.to_lowercase().contains(&q)
                        || s.opening.to_lowercase().contains(&q)
                        || s.id().contains(&q)
                        || s.model
                            .as_ref()
                            .is_some_and(|m| m.to_lowercase().contains(&q))
                })
                .map(|(i, _)| i)
                .collect(),
            Source::Models(items) | Source::Efforts(items) => items
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    let fields = match m.selection {
                        Selection::Model(_) => {
                            format!("{} {} {}", m.value, m.name, m.detail).to_lowercase()
                        }
                        Selection::Effort(_) => m.name.to_lowercase(),
                    };
                    q.split_whitespace().all(|word| fields.contains(word))
                })
                .map(|(i, _)| i)
                .collect(),
        };
        self.selected = 0;
        self.error.clear();
    }
    pub(super) fn insert(&mut self, text: &str) {
        self.query.push_str(&text.replace('\n', " "));
        self.filter();
    }
    pub(super) fn navigate(&mut self, key: Command) {
        let last = self.matches.len().saturating_sub(1);
        self.error.clear();
        self.selected = match key {
            Command::Vertical(n) => self.selected.saturating_add_signed(n),
            Command::Page(n) | Command::HistoryPage(n) => self
                .selected
                .saturating_add_signed(n * self.page.max(1) as isize),
            Command::Home | Command::DraftStart => 0,
            Command::End | Command::DraftEnd => last,
            _ => self.selected,
        }
        .min(last);
    }
}

impl Chat {
    fn open_picker(&mut self, source: Source) {
        let query = self
            .draft
            .trim_start()
            .split_once(char::is_whitespace)
            .map_or("", |(_, q)| q.trim())
            .replace('\n', " ");
        self.draft.clear();
        self.cursor = 0;
        self.attachments.clear();
        let mut picker = Picker {
            source,
            query,
            matches: Vec::new(),
            selected: 0,
            page: 1,
            error: String::new(),
        };
        picker.filter();
        if picker.inline_command().is_some() && picker.query.is_empty() {
            picker.selected = (0..picker.matches.len())
                .find(|&i| picker.choice(i).is_some_and(|m| m.active))
                .unwrap_or(0);
        }
        self.picker = Some(picker);
    }

    pub(super) fn open_resume(&mut self) {
        use anyhow::Context;
        match self
            .directory
            .as_ref()
            .context("Session storage unavailable")
            .and_then(SessionDir::list)
        {
            Ok(entries) => self.open_picker(Source::Sessions(entries)),
            Err(e) => {
                self.open_picker(Source::Sessions(Vec::new()));
                self.picker.as_mut().unwrap().error = e.to_string();
            }
        }
    }

    pub(super) fn open_models(&mut self) {
        let active = self
            .model_override
            .as_deref()
            .unwrap_or(&self.config.default_model);
        let mut models = Vec::new();
        for (key, provider) in &self.config.providers {
            for model in &provider.models {
                let settings = self.config.effective_model_settings(key, model);
                if settings.as_ref().is_some_and(|s| s.enabled == Some(false)) {
                    continue;
                }
                let id = format!("{key}/{model}");
                let name = settings
                    .as_ref()
                    .and_then(|s| s.display_name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model);
                models.push(Choice {
                    active: active == id || (!active.contains('/') && active == model),
                    detail: format!("ID  {id}"),
                    selection: Selection::Model(id),
                    name: clean(name).replace('\n', " "),
                    value: clean(provider.display(key)).replace('\n', " "),
                });
            }
        }
        self.open_picker(Source::Models(models));
    }

    // A bare --model is accepted only when the provider is unambiguous.
    pub fn active_model_id(&self) -> Option<String> {
        let name = self
            .model_override
            .as_deref()
            .unwrap_or(&self.config.default_model);
        if name.contains('/') {
            return self.config.select(Some(name)).ok().map(|_| name.to_owned());
        }
        self.config
            .providers
            .iter()
            .find(|(_, p)| p.models.iter().any(|id| id == name))
            .map(|(key, _)| format!("{key}/{name}"))
    }

    pub fn active_effort_override(&self) -> Option<Effort> {
        let id = self.active_model_id()?;
        let (key, model) = id.split_once('/')?;
        let level = *self.config.effort_overrides.get(&id)?;
        let settings = self.config.effective_model_settings(key, model);
        supports_effort(settings.as_ref(), level).then_some(level)
    }

    pub(super) fn open_effort(&mut self) {
        let Some(id) = self.active_model_id() else {
            self.open_picker(Source::Efforts(Vec::new()));
            return;
        };
        let (key, model) = id.split_once('/').unwrap();
        let (provider, _) = self.config.select(Some(&id)).unwrap();
        let mut settings = self
            .config
            .effective_model_settings(key, model)
            .unwrap_or_default();
        let active = self.active_effort_override();
        let api = settings.api.unwrap_or(provider.api);
        let mut items = Vec::new();
        for level in std::iter::once(None).chain(Effort::ALL.map(Some)) {
            if let Some(level) = level {
                if !supports_effort(Some(&settings), level) {
                    continue;
                }
                settings.thinking.get_or_insert_default().default_effort = Some(level);
            }
            // Preview the same typed JSON the active API will send, including
            // fixed budgets, omitted fields and custom paths.
            let mut payload = serde_json::json!({});
            api.thinking(&mut payload, &settings);
            let mut field = Vec::new();
            let mut value = &payload;
            while let Some((key, child)) = value.as_object().and_then(|o| o.iter().next()) {
                field.push(key.as_str());
                value = child;
            }
            let (value, detail) = if field.is_empty() {
                ("Omit".into(), "No thinking parameter".into())
            } else {
                (value.to_string(), format!("{} = {value}", field.join(".")))
            };
            items.push(Choice {
                selection: Selection::Effort(level),
                name: level.map_or("Default", Effort::label).into(),
                value,
                detail,
                active: level == active,
            });
        }
        self.open_picker(Source::Efforts(items));
        if let Some(p) = &mut self.picker
            && matches!(&p.source, Source::Efforts(items) if items.len() == 1)
        {
            p.error = "No selectable efforts. Check /provider".into();
        }
    }

    pub(super) fn picker_key(&mut self, key: u8) -> bool {
        let p = self.picker.as_mut().unwrap();
        match key {
            4 => return false,
            3 if p.query.is_empty() => return false,
            3 | 23 => {
                p.query.clear();
                p.filter();
            }
            8 | 127 => {
                p.query.truncate(
                    p.query
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(i, _)| i),
                );
                p.filter();
            }
            13 => {
                if let Some(choice) = p.choice(p.selected) {
                    self.selection = Some(choice.selection.clone());
                } else if let Some(session) = p.entry(p.selected) {
                    self.session_action = Some(SessionAction::Resume(session.path.clone()));
                }
            }
            32.. => {
                self.pending.push(key);
                match std::str::from_utf8(&self.pending) {
                    Ok(t) => p.insert(&clean(t)),
                    Err(e) if e.error_len().is_none() => return true,
                    _ => {}
                }
                self.pending.clear();
            }
            _ => {}
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Renderer;

    fn chat() -> Chat {
        let config = toml::from_str(r#"
            default_model = "alpha/one"
            [providers.alpha]
            name = "Cloud"
            api = "chat-completions"
            base_url = "https://example.com"
            models = ["one", "two", "hidden", "three", "four", "five", "six", "seven", "eight", "nine"]
            [providers.alpha.settings.hidden]
            enabled = false
            [providers.alpha.settings.two]
            display_name = "Fast 界"
            [providers.beta]
            api = "responses"
            base_url = "https://example.org"
            models = ["lab/two"]
        "#).unwrap();
        Chat {
            config,
            status: Some("(Cloud) one".into()),
            ..Default::default()
        }
    }

    #[test]
    fn effort_choices_preview_the_typed_payload_and_respect_supported_levels() {
        let mut chat = chat();
        chat.model_override = Some("one".into());
        let settings = chat.config.model_settings_mut("alpha", "one");
        settings.thinking = Some(
            toml::from_str(
                r#"
            default_effort = "low"
            efforts = ["off", "low", "medium", "high", "max"]
            format = "custom:vendor.compute"
            [mapping]
            off = false
            low = "economy"
            medium = "unsupported"
            high = 8192
            max = "omit"
        "#,
            )
            .unwrap(),
        );
        let original = chat.config.clone();
        chat.input(b"/effort\r");
        let picker = chat.picker.as_ref().unwrap();
        let details: Vec<_> = (0..picker.matches.len())
            .map(|i| {
                let item = picker.choice(i).unwrap();
                (item.name.as_str(), item.detail.as_str())
            })
            .collect();
        assert_eq!(
            details,
            [
                ("Default", "vendor.compute = \"economy\""),
                ("Off", "vendor.compute = false"),
                ("Low", "vendor.compute = \"economy\""),
                ("High", "vendor.compute = 8192"),
                ("Max", "No thinking parameter"),
            ]
        );
        let mut renderer = Renderer::default();
        chat.input(b"hi");
        let frame = renderer.render(&mut chat, (60, 16));
        assert!(frame.contains("Thinking effort") && frame.contains("vendor.compute = 8192"));
        chat.input(b"\x1b[13u");
        assert_eq!(chat.selection, Some(Selection::Effort(Some(Effort::High))));
        assert_eq!(chat.config, original);
    }

    #[test]
    fn effort_override_is_scoped_to_the_model_and_keeps_fixed_budget_and_omit() {
        let mut chat = chat();
        let settings = chat.config.model_settings_mut("alpha", "one");
        settings.thinking = Some(
            toml::from_str(
                r#"
            format = "thinking-budget"
            budget = 2048
            efforts = ["low", "high", "max"]
            [mapping]
            high = 4096
            max = "omit"
        "#,
            )
            .unwrap(),
        );
        chat.config
            .effort_overrides
            .insert("alpha/one".into(), Effort::High);
        chat.input(b"/effort\r");
        let p = chat.picker.as_ref().unwrap();
        assert_eq!(p.selected, 2);
        assert_eq!(p.choice(1).unwrap().value, "2048");
        assert_eq!(p.choice(2).unwrap().value, "4096");
        assert_eq!(p.choice(3).unwrap().value, "Omit");
        chat.input(b"\x1b[H\r");
        assert_eq!(chat.selection, Some(Selection::Effort(None)));
        chat.model_override = Some("beta/lab/two".into());
        assert_eq!(chat.active_effort_override(), None);
        assert!(
            chat.config
                .with_efforts()
                .model_settings("beta", "lab/two")
                .is_none()
        );
        chat.input(b"\x1b[27u/effort low\r");
        let p = chat.picker.as_ref().unwrap();
        assert_eq!(p.choice(0).unwrap().detail, "reasoning.effort = \"low\"");
    }

    #[test]
    fn effort_does_not_offer_levels_without_a_model_or_when_disabled() {
        let mut local = Chat::default();
        local.input(b"/effort\r\r");
        assert!(local.selection.is_none());
        let mut chat = chat();
        chat.config.model_settings_mut("alpha", "one").thinking = Some(crate::config::Thinking {
            support: Some(Tristate::Disabled),
            ..Default::default()
        });
        chat.input(b"/effort high\r\r");
        assert!(chat.selection.is_none());
    }

    #[test]
    fn model_picker_searches_names_providers_and_ids_without_submitting() {
        for enter in ["\r", "\x1b[13u", "\x1b[27;1;13~"] {
            let mut chat = chat();
            chat.input(b"/models hidden\r");
            chat.input(enter.as_bytes());
            assert!(chat.selection.is_none());
            chat.input(b"\x03\x1b[200~CLOUD fast\x1b[201~");
            for byte in " 界".bytes() {
                chat.input(&[byte]);
            }
            assert_eq!(chat.picker.as_ref().unwrap().matches.len(), 1);
            chat.input(b"\x7f");
            assert_eq!(chat.picker.as_ref().unwrap().query, "CLOUD fast ");
            chat.input(enter.as_bytes());
            assert_eq!(chat.selection, Some(Selection::Model("alpha/two".into())));
            assert!(chat.messages.is_empty() && chat.submission.is_none());
            assert_eq!(chat.config.default_model, "alpha/one");
        }
        let mut chat = chat();
        chat.input(b"/models beta/lab\r\r");
        assert_eq!(
            chat.selection,
            Some(Selection::Model("beta/lab/two".into()))
        );
    }

    #[test]
    fn model_panel_pages_resizes_and_restores_the_composer() {
        let mut chat = chat();
        chat.model_override = Some("alpha/two".into());
        let mut renderer = Renderer::default();
        chat.input(b"/mod\r");
        let frame = renderer.render(&mut chat, (70, 20));
        assert!(frame.contains("Select model") && frame.contains("2/10"));
        assert!(frame.contains("› ✓ Fast 界"));
        assert!(frame.contains("alpha/two"));
        let picker = chat.picker.as_ref().unwrap();
        let page = picker.page;
        assert!(20 - page > chat.composer.area.end);
        chat.input(b"\x1b[6~");
        assert_eq!(chat.picker.as_ref().unwrap().selected, 1 + page);
        chat.input(b"\x1b[H\x1bOB\x1b[57353u");
        assert_eq!(chat.picker.as_ref().unwrap().selected, 2);
        chat.input(b"\x1b[<65;10;15M");
        assert_eq!(chat.picker.as_ref().unwrap().selected, 5);
        chat.input(b"\x1b[F");
        for cols in [8, 16, 20, 30, 50, 80] {
            for rows in 3..=24 {
                let frame = renderer.render(&mut chat, (cols, rows));
                if cols >= 20 && rows >= 8 {
                    assert!(frame.contains("lab/two") && frame.contains("10/10"));
                }
            }
        }
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        let frame = renderer.render(&mut chat, (80, 24));
        assert!(frame.contains("\x1b[?25h") && !frame.contains("Select model"));
        assert!(chat.draft.is_empty() && chat.selection.is_none());
    }

    #[test]
    fn immediate_command_after_picker_escape_keeps_its_slash() {
        let mut chat = chat();
        chat.input(b"/models\r\x1b");
        assert!(chat.picker_escape_pending());
        chat.input(b"[B");
        assert_eq!(chat.picker.as_ref().unwrap().selected, 1);
        chat.input(b"\x1b/effort low\r");
        let picker = chat.picker.as_ref().unwrap();
        assert_eq!(picker.inline_command(), Some("/effort"));
        assert_eq!(picker.query, "low");
        chat.input(b"\x1b/models\r");
        assert_eq!(
            chat.picker.as_ref().unwrap().inline_command(),
            Some("/models")
        );
    }

    #[test]
    fn model_picker_handles_empty_config_and_cancellation() {
        let mut chat = Chat::default();
        chat.input(b"/models\r\r");
        assert!(
            Renderer::default()
                .render(&mut chat, (60, 20))
                .contains("/provider")
        );
        assert!(chat.selection.is_none());
        chat.input(b"\x1b[27u");
        assert!(chat.picker.is_none());
        chat.input(b"/models\r");
        assert!(!chat.input(&[4]));
    }

    #[test]
    fn pickers_read_effective_settings_from_presets() {
        let config = toml::from_str(
            r#"
            default_model = "alpha/smart"
            [presets.hidden]
            enabled = false
            [presets.reasoner]
            display_name = "Smart Preset"
            thinking.default_effort = "low"
            thinking.efforts = ["low", "high"]
            [presets.disabled-think]
            thinking.support = "disabled"
            [providers.alpha]
            api = "responses"
            base_url = "https://example.com"
            models = [
                { id = "secret", preset = "hidden" },
                { id = "smart", preset = "reasoner", effort = "high" },
                { id = "bad-override", preset = "reasoner", effort = "medium" },
                { id = "no-think", preset = "disabled-think", effort = "low" },
            ]
        "#,
        )
        .unwrap();
        let mut chat = Chat {
            config,
            ..Default::default()
        };
        chat.input(b"/models\r");
        let p = chat.picker.as_ref().unwrap();
        let names: Vec<_> = (0..p.matches.len())
            .map(|i| p.choice(i).unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["Smart Preset", "Smart Preset", "no-think"]);
        assert_eq!(
            p.choice(0).unwrap().selection,
            Selection::Model("alpha/smart".into())
        );
        assert_eq!(chat.active_effort_override(), Some(Effort::High));

        chat.input(b"\x1b[27u/effort\r");
        let p = chat.picker.as_ref().unwrap();
        let details: Vec<_> = (0..p.matches.len())
            .map(|i| {
                let item = p.choice(i).unwrap();
                (item.name.as_str(), item.detail.as_str(), item.active)
            })
            .collect();
        assert_eq!(
            details,
            [
                ("Default", "reasoning.effort = \"low\"", false),
                ("Low", "reasoning.effort = \"low\"", false),
                ("High", "reasoning.effort = \"high\"", true),
            ]
        );

        chat.model_override = Some("alpha/bad-override".into());
        assert_eq!(chat.active_effort_override(), None);

        chat.model_override = Some("alpha/no-think".into());
        assert_eq!(chat.active_effort_override(), None);
        chat.input(b"\x1b[27u/effort\r");
        let p = chat.picker.as_ref().unwrap();
        assert_eq!(p.matches.len(), 1);
        assert!(p.error.contains("No selectable efforts"), "{}", p.error);
    }
}
