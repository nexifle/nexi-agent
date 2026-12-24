//! Shared search and navigation for sessions, models and thinking effort.
use super::*;
#[cfg(test)]
use crate::config::Tristate;
use crate::config::{Effort, SettingId, SettingPatch, supports_effort};
use crate::storage::Summary;

#[derive(Clone, Debug, PartialEq)]
pub enum Selection {
    Model(String),
    Effort(Option<Effort>),
    /// Patch for a `/config` `Model`/`Effort` row, applied to the parked panel.
    Setting(SettingPatch),
    Fork(ForkTarget),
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
    Fork(Vec<Choice>),
    /// Rows of one `/config` setting, opened from the panel.
    Setting {
        id: SettingId,
        choices: Vec<Choice>,
    },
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
            Source::Fork(_) => Some("/fork"),
            Source::Setting { .. } => Some("/config"),
        }
    }

    pub fn truncate_name_end(&self) -> bool {
        matches!(self.source, Source::Fork(_))
    }

    pub fn show_active_mark(&self) -> bool {
        !matches!(self.source, Source::Fork(_))
    }

    pub fn wide_panel(&self) -> bool {
        matches!(self.source, Source::Fork(_))
    }

    /// Rows whose value column holds a payload rather than a provider label.
    pub fn wide_value(&self) -> bool {
        matches!(
            &self.source,
            Source::Efforts(_)
                | Source::Setting {
                    id: SettingId::SubagentEffort,
                    ..
                }
        )
    }
    /// Header of the inline picker panel, in long and short form.
    pub fn heading(&self, wide: bool) -> &'static str {
        let (long, short) = match &self.source {
            Source::Models(_) => (" Select model ", " Models "),
            Source::Efforts(_) => (" Thinking effort ", " Effort "),
            Source::Fork(_) => (" Fork session ", " Fork "),
            Source::Setting { id, .. } => match id {
                SettingId::SubagentModel => (" Subagent model ", " Model "),
                SettingId::SubagentEffort => (" Subagent effort ", " Effort "),
                _ => (" Config ", " Config "),
            },
            Source::Sessions(_) => ("", ""),
        };
        if wide { long } else { short }
    }

    pub fn empty_message(&self) -> &'static str {
        match &self.source {
            Source::Models(items) if items.is_empty() => "Use /provider to enable models",
            Source::Efforts(items) if items.is_empty() => "Use /models to select a model",
            Source::Efforts(_) => "No matching efforts",
            Source::Fork(_) => "No matching prompts",
            Source::Setting { .. } => "No matching options",
            _ => "No matching models",
        }
    }

    pub fn choice(&self, index: usize) -> Option<&Choice> {
        match &self.source {
            Source::Models(items) | Source::Efforts(items) | Source::Fork(items) => {
                items.get(*self.matches.get(index)?)
            }
            Source::Setting { choices, .. } => choices.get(*self.matches.get(index)?),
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
        let matches = |items: &[Choice]| -> Vec<usize> {
            items
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    let fields = format!("{} {} {}", m.value, m.name, m.detail).to_lowercase();
                    q.split_whitespace().all(|word| fields.contains(word))
                })
                .map(|(i, _)| i)
                .collect()
        };
        self.matches = match &self.source {
            Source::Sessions(entries) => entries
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    s.title.to_lowercase().contains(&q)
                        || s.opening.to_lowercase().contains(&q)
                        || s.id().contains(&q)
                        || (s.forked && !q.is_empty() && "[fork]".contains(&q))
                        || s.model
                            .as_ref()
                            .is_some_and(|m| m.to_lowercase().contains(&q))
                })
                .map(|(i, _)| i)
                .collect(),
            Source::Models(items) | Source::Efforts(items) | Source::Fork(items) => matches(items),
            Source::Setting { choices, .. } => matches(choices),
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

    pub(super) fn open_fork(&mut self) {
        if self.waiting || self.compacting {
            self.draft.clear();
            self.cursor = 0;
            self.attachments.clear();
            self.messages.push((
                '!',
                "Wait for the current response to finish before running /fork.".into(),
            ));
            self.scroll.push(Scroll::Bottom);
            return;
        }
        let prompts: Vec<(usize, &str)> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(msg_idx, (mark, text))| {
                (*mark == '›').then_some((msg_idx, text.as_str()))
            })
            .collect();
        if prompts.is_empty() {
            self.draft.clear();
            self.cursor = 0;
            self.attachments.clear();
            self.messages
                .push(('!', "No prompts in this session to fork.".into()));
            self.scroll.push(Scroll::Bottom);
            return;
        }
        let mut choices = Vec::with_capacity(prompts.len() + 1);
        for (prompt_idx, (msg_idx, text)) in prompts.iter().enumerate() {
            let num = prompt_idx + 1;
            let collapsed = clean(text)
                .replace('\n', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let preview = if collapsed.is_empty() {
                "(empty prompt)".to_owned()
            } else {
                collapsed.chars().take(500).collect()
            };
            let detail = match prompt_idx {
                0 => "Start before prompt #1 · load prompt #1 into composer".to_owned(),
                1 => "Keep prompt #1 · load prompt #2 into composer".to_owned(),
                _ => format!("Keep prompts #1–#{prompt_idx} · load prompt #{num} into composer"),
            };
            choices.push(Choice {
                selection: Selection::Fork(ForkTarget::BeforePrompt {
                    prompt_index: prompt_idx,
                    message_index: *msg_idx,
                }),
                name: format!("{num}. {preview}"),
                value: format!("{prompt_idx} kept"),
                detail,
                active: false,
            });
        }
        let total = prompts.len();
        choices.push(Choice {
            selection: Selection::Fork(ForkTarget::Latest),
            name: format!("{}. Latest", total + 1),
            value: format!("{total} kept"),
            detail: format!(
                "Duplicate full session ({total} {})",
                if total == 1 { "prompt" } else { "prompts" }
            ),
            active: true,
        });
        self.open_picker(Source::Fork(choices));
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
        self.reload_config_from_disk();
        let active = self
            .model_override
            .as_deref()
            .unwrap_or(&self.config.default_model)
            .to_owned();
        let models = self
            .config
            .model_choices()
            .into_iter()
            .map(|choice| {
                let bare = choice.id.split_once('/').map_or("", |(_, model)| model);
                let current = active == choice.id || (!active.contains('/') && active == bare);
                Choice {
                    active: current,
                    selection: Selection::Model(choice.id),
                    name: choice.name,
                    value: choice.provider,
                    detail: choice.detail,
                }
            })
            .collect();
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
        self.reload_config_from_disk();
        let Some(id) = self.active_model_id() else {
            self.open_picker(Source::Efforts(Vec::new()));
            return;
        };
        let active = self.active_effort_override();
        let items = self
            .config
            .effort_options(&id)
            .into_iter()
            .map(|option| Choice {
                selection: Selection::Effort(option.level),
                name: option.label(),
                value: option.value,
                detail: option.detail,
                active: option.level == active,
            })
            .collect::<Vec<_>>();
        self.open_picker(Source::Efforts(items));
        if let Some(p) = &mut self.picker
            && matches!(&p.source, Source::Efforts(items) if items.len() == 1)
        {
            p.error = "No selectable efforts. Check /provider".into();
        }
    }

    /// Opens the shared selector for a `/config` `Model`/`Effort` row. The
    /// panel parks itself first, so the screen is exactly the `/models` picker.
    pub(super) fn open_setting(&mut self, id: SettingId) {
        let choices = self
            .config
            .setting_choices(id)
            .into_iter()
            .map(|row| Choice {
                selection: Selection::Setting(row.patch),
                name: row.label,
                value: row.value,
                detail: row.detail,
                active: row.active,
            })
            .collect();
        self.open_picker(Source::Setting { id, choices });
    }

    /// Applies a selector result to the parked `/config` panel and returns to it.
    fn apply_setting_pick(&mut self, patch: SettingPatch) {
        self.picker = None;
        let Some(mut panel) = self.parked_panel.take() else {
            return;
        };
        panel.apply_pick(patch);
        if let Some(save) = panel.take_saved() {
            self.apply_panel_save(save);
        }
        panel.set_context(self.config.setting_context(self.model_override.as_deref()));
        self.composer_panel = Some(panel);
    }

    /// Returns to the parked `/config` panel when the selector closes unpicked.
    pub(super) fn restore_parked_panel(&mut self) {
        if let Some(panel) = self.parked_panel.take() {
            self.composer_panel = Some(panel);
        }
    }

    pub(super) fn picker_key(&mut self, key: u8) -> bool {
        let mut picked = None;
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
                    picked = Some(choice.selection.clone());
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
        match picked {
            Some(Selection::Setting(patch)) => self.apply_setting_pick(patch),
            Some(Selection::Fork(target)) => {
                self.session_action = Some(SessionAction::Fork(target))
            }
            Some(selection) => self.selection = Some(selection),
            None => {}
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
    fn config_picker_hands_input_back_across_batched_and_split_reads() {
        for chunk_size in [usize::MAX, 1] {
            for (close, expected) in [
                (b"one\r".as_slice(), Some("alpha/one")),
                (b"\x1b[27u", None),
                (b"\x1b[27;1;27~", None),
                (b"\x1b", None),
                (b"\x1b\x1b[<65;10;15M", None),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let mut chat = chat();
                chat.config_path = dir.path().join("config.toml");
                assert!(chat.input(b"/config subagent model\r"));
                for chunk in b"\r\x1b[C".chunks(chunk_size) {
                    assert!(chat.input(chunk));
                }
                assert!(chat.picker.is_some() && chat.parked_panel.is_some());
                assert_eq!(chat.config.subagent_model, None);

                // Search the restored panel, replacing its original filter.
                let input = [close, b"/\x03rto\r"].concat();
                for chunk in input.chunks(chunk_size) {
                    assert!(chat.input(chunk));
                }
                assert_eq!(chat.config.subagent_model.as_deref(), expected);
                assert!(chat.picker.is_none() && chat.draft.is_empty());
                assert!(chat.pending.is_empty());
                let panel = chat.composer_panel.as_ref().unwrap();
                let text = panel.lines(100).join("\n");
                assert!(
                    text.contains("/ rto") && text.contains("Request timeout"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn effort_pickers_search_the_same_payload_fields() {
        let mut chat = chat();
        chat.config.subagent_model = Some("alpha/one".into());
        chat.config.model_settings_mut("alpha", "one").thinking = Some(
            toml::from_str(
                r#"
                format = "custom:vendor.compute"
                efforts = ["low", "high"]
                [mapping]
                low = 1024
                high = 8192
            "#,
            )
            .unwrap(),
        );
        chat.open_effort();
        chat.input(b"VENDOR 8192");
        let count = chat.picker.as_ref().unwrap().matches.len();
        assert!(count > 0);
        chat.open_setting(SettingId::SubagentEffort);
        chat.input(b"VENDOR 8192");
        assert_eq!(chat.picker.as_ref().unwrap().matches.len(), count);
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
    fn config_selector_is_the_models_picker_and_applies_its_patch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config: Config = toml::from_str(
            r#"
[providers.alpha]
name = "Cloud"
api = "chat-completions"
base_url = "https://example.com/v1"
models = ["one", "two", "hidden"]
[providers.alpha.settings.two]
display_name = "Fast 界"
[providers.alpha.settings.hidden]
enabled = false
[providers.beta]
api = "responses"
base_url = "https://example.org/v1"
models = ["lab/three"]
"#,
        )
        .unwrap();
        config.save(&path).unwrap();
        let mut chat = Chat {
            config,
            config_path: path.clone(),
            ..Default::default()
        };

        // `/models` rows are the reference the `/config` selector must reuse.
        chat.input(b"/models\r");
        let picker = chat.picker.as_ref().unwrap();
        let models_rows: Vec<(String, String, String)> = (0..picker.matches.len())
            .map(|index| {
                let choice = picker.choice(index).unwrap();
                (
                    choice.name.clone(),
                    choice.value.clone(),
                    choice.detail.clone(),
                )
            })
            .collect();
        assert_eq!(models_rows.len(), 3);
        chat.picker = None;

        // Enter on the Subagent model row parks the panel and hands the row to
        // that same picker: same rows, header, search field and hints.
        chat.input(b"/config\r");
        assert!(chat.composer_panel.is_some());
        // End lands on SessionMemory (10); step up three rows to SubagentModel (7).
        chat.input(b"\x1b[F\x1b[A\x1b[A\x1b[A\r");
        assert!(
            chat.composer_panel.is_none(),
            "the panel parks while picking"
        );
        let picker = chat.picker.as_ref().unwrap();
        assert_eq!(picker.inline_command(), Some("/config"));
        assert_eq!(picker.heading(true), " Subagent model ");
        let rows: Vec<(String, String, String)> = (0..picker.matches.len())
            .skip(1)
            .map(|index| {
                let choice = picker.choice(index).unwrap();
                (
                    choice.name.clone(),
                    choice.value.clone(),
                    choice.detail.clone(),
                )
            })
            .collect();
        assert_eq!(rows, models_rows, "only the Inherit row is config-only");
        let mut renderer = Renderer::default();
        let frame = renderer.render(&mut chat, (70, 20));
        assert!(frame.contains("Subagent model") && frame.contains("1/4"));
        assert!(frame.contains("Inherit current model"));
        assert!(
            !frame.contains("Compaction") && !frame.contains("Config ›"),
            "the panel is not drawn behind the selector: {frame}"
        );

        // Typing filters like `/models` does; Enter applies the picked patch,
        // restores the panel and publishes the config change.
        chat.input("fast".as_bytes());
        assert_eq!(chat.picker.as_ref().unwrap().matches.len(), 1);
        chat.input(b"\r");
        assert!(chat.picker.is_none());
        assert!(chat.composer_panel.is_some(), "the panel comes back");
        let frame = renderer.render(&mut chat, (70, 20));
        assert!(
            frame.contains("Subagent model") && !frame.contains("Inherit current model"),
            "the panel returns with the saved value: {frame}"
        );
        assert_eq!(chat.config.subagent_model.as_deref(), Some("alpha/two"));
        assert_eq!(
            chat.take_config_change().unwrap().subagent_model.as_deref(),
            Some("alpha/two")
        );
        assert_eq!(
            Config::load(&path)
                .unwrap()
                .unwrap()
                .subagent_model
                .as_deref(),
            Some("alpha/two")
        );

        // The effort selector lists the rows `/effort` shows for that model.
        chat.input(b"\x1b[B\r");
        let picker = chat.picker.as_ref().unwrap();
        assert_eq!(picker.heading(true), " Subagent effort ");
        let rows: Vec<(String, String)> = (0..picker.matches.len())
            .map(|index| {
                let choice = picker.choice(index).unwrap();
                (choice.name.clone(), choice.detail.clone())
            })
            .collect();
        assert_eq!(rows[0].0, "Default");
        assert!(rows.iter().any(|(name, _)| name == "High"), "{rows:?}");

        // Esc cancels the selector and returns to the panel without saving.
        chat.input(b"\x1b");
        assert!(chat.expire_escape());
        assert!(chat.picker.is_none());
        assert!(chat.composer_panel.is_some());
        assert!(
            Config::load(&path)
                .unwrap()
                .unwrap()
                .subagent_effort
                .is_none()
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

    #[test]
    fn fork_picker_lists_prompts_defaults_to_latest_filters_and_handles_keys() {
        let mut chat = Chat::default();
        // Empty session shows notice and does not open a picker.
        chat.input(b"/fork\r");
        assert!(chat.picker.is_none());
        assert!(
            chat.messages
                .last()
                .unwrap()
                .1
                .contains("No prompts in this session to fork.")
        );

        // Busy session refuses /fork cleanly (direct call simulates compacting).
        chat.compacting = true;
        chat.open_fork();
        assert!(chat.picker.is_none());
        assert!(
            chat.messages
                .last()
                .unwrap()
                .1
                .contains("Wait for the current response to finish")
        );
        chat.compacting = false;

        chat.messages.clear();
        chat.input(b"prompt A\r");
        chat.messages.push(('●', "reply A".into()));
        chat.input(b"prompt B\r");
        chat.messages.push(('●', "reply B".into()));
        chat.input(b"prompt C with a very long description that should truncate cleanly on the right side\r");
        chat.messages.push(('●', "reply C".into()));

        // Waiting blocks /fork in submit so it never becomes a steer.
        chat.waiting = true;
        chat.input(b"/fork\r");
        assert!(chat.picker.is_none());
        assert!(chat.steers.is_empty());
        assert_eq!(chat.draft, "/fork");
        chat.draft.clear();
        chat.cursor = 0;
        chat.waiting = false;

        for (up, enter, escape) in [
            ("\x1b[A", "\r", "\x1b"),
            ("\x1bOA", "\x1b[13u", "\x1b[27u"),
            ("\x1b[57352u", "\x1b[27;1;13~", "\x1b[27;1;27~"),
        ] {
            chat.session_action = None;
            chat.input(b"/fork\r");
            let p = chat.picker.as_ref().unwrap();
            assert_eq!(p.inline_command(), Some("/fork"));
            assert_eq!(p.heading(true), " Fork session ");
            assert_eq!(p.matches.len(), 4);
            // Latest is pre-selected by default.
            assert_eq!(p.selected, 3);
            assert_eq!(p.choice(0).unwrap().name, "1. prompt A");
            assert_eq!(p.choice(1).unwrap().name, "2. prompt B");
            assert!(p.choice(2).unwrap().name.starts_with("3. prompt C"));
            assert_eq!(p.choice(3).unwrap().name, "4. Latest");
            assert_eq!(
                p.choice(3).unwrap().selection,
                Selection::Fork(ForkTarget::Latest)
            );
            assert_eq!(p.choice(0).unwrap().value, "0 kept");
            assert_eq!(p.choice(2).unwrap().value, "2 kept");

            // Render across narrow and wide sizes; right-truncation preserves "3. ".
            let mut renderer = Renderer::default();
            for cols in [8, 20, 40, 60, 80, 100] {
                for rows in [3, 8, 12, 20, 24] {
                    let frame = renderer.render(&mut chat, (cols, rows));
                    if cols >= 40 && rows >= 12 {
                        assert!(frame.contains("Fork session"), "{frame}");
                        assert!(frame.contains("4. Latest"), "{frame}");
                        assert!(!frame.contains("✓"), "{frame}");
                    }
                }
            }
            let wide_frame = renderer.render(&mut chat, (60, 20));
            assert!(wide_frame.contains("3. prompt C"), "{wide_frame}");

            // Esc cancels cleanly.
            chat.input(escape.as_bytes());
            if escape == "\x1b" {
                assert!(chat.expire_escape());
            }
            assert!(chat.picker.is_none());
            assert!(chat.session_action.is_none());

            // Navigate up from Latest (3) to prompt C (2) and confirm.
            chat.input(b"/fork\r");
            chat.input(up.as_bytes());
            assert_eq!(chat.picker.as_ref().unwrap().selected, 2);
            chat.input(enter.as_bytes());
            assert!(matches!(
                chat.session_action,
                Some(SessionAction::Fork(ForkTarget::BeforePrompt {
                    prompt_index: 2,
                    message_index: 4,
                }))
            ));
            chat.close_picker();
        }

        // Filtering by number, text, and "latest".
        chat.input(b"/fork 2.\r");
        assert_eq!(chat.picker.as_ref().unwrap().matches.len(), 1);
        assert_eq!(
            chat.picker.as_ref().unwrap().choice(0).unwrap().name,
            "2. prompt B"
        );
        chat.close_picker();
        chat.input(b"/fork latest\r");
        assert_eq!(chat.picker.as_ref().unwrap().matches.len(), 1);
        assert_eq!(
            chat.picker.as_ref().unwrap().choice(0).unwrap().name,
            "4. Latest"
        );
        chat.close_picker();
        chat.input(b"/fork zzz-no-match\r");
        assert!(chat.picker.as_ref().unwrap().matches.is_empty());
        assert_eq!(
            chat.picker.as_ref().unwrap().empty_message(),
            "No matching prompts"
        );
    }
}
