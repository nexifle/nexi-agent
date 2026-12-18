//! Automatic compaction counts the active request, not cumulative billing usage.
use super::*;
use crate::config::{AutoCompactScope, Config};

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) struct Window {
    active: u64,
    prefill: Option<u64>,
    observed: bool,
}

impl Window {
    pub(super) fn observe(&mut self, reply: &Reply, estimate: u64) {
        let usage = reply.usage;
        let input = usage.input.unwrap_or(estimate);
        if !self.observed {
            if usage.input.is_some() || self.prefill.is_none() {
                self.prefill = Some(input);
            }
            self.observed = usage.input.is_some();
        }
        self.active = usage.total.unwrap_or_else(|| {
            input.saturating_add(
                usage
                    .output
                    .unwrap_or((reply.text.len() as u64).div_ceil(4)),
            )
        });
    }

    pub(super) fn add_outputs(&mut self, items: &Value) {
        // Assistant calls are already counted by the preceding completion.
        for item in items.as_array().into_iter().flatten() {
            if item["role"] == "tool"
                || item["type"] == "function_call_output"
                || item["role"] == "user"
            {
                self.active = self.active.saturating_add(context::cost(item).div_ceil(4));
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Policy {
    limit: u64,
    scope: AutoCompactScope,
    hard: u64,
    post_percent: u8,
}

impl Policy {
    pub(super) fn new(config: &Config, settings: &ModelSettings) -> Self {
        let window = settings.context_window.map(|v| v.get());
        Self {
            limit: config.auto_compact_limit(window),
            scope: config.model_auto_compact_token_limit_scope,
            hard: (u128::from(window.unwrap_or(128_000)) * 95 / 100) as u64,
            post_percent: config.model_post_turn_compact_threshold_percent,
        }
    }

    pub(super) fn due(self, window: Window, post: bool) -> bool {
        if window.active == 0 || (post && self.post_percent == 0) {
            return false;
        }
        let counted = match self.scope {
            AutoCompactScope::Total => window.active,
            AutoCompactScope::BodyAfterPrefix => window
                .active
                .saturating_sub(window.prefill.unwrap_or(window.active)),
        };
        counted >= self.limit
            || window.active >= self.hard
            || (post
                && u128::from(window.active) * 100
                    >= u128::from(self.hard) * u128::from(self.post_percent))
    }
}

impl Llm {
    pub(crate) fn with_compaction(mut self, config: &Config) -> Self {
        self.policy = Policy::new(config, &self.settings);
        self
    }

    pub(super) fn auto_compact(
        &self,
        tools: &Tools,
        base: &Value,
        prefix: usize,
        mode: Tristate,
        progress: &mut dyn FnMut(Progress) -> Result<()>,
        usage: &mut dyn FnMut(Usage, u64) -> Result<()>,
    ) -> Result<()> {
        ensure!(!tools.cancelled(), "Stopped by user");
        let mut snapshot = base.clone();
        tools
            .context
            .borrow_mut()
            .project(self, tools, &mut snapshot)?;
        progress(Progress::Compaction("Compacting context…"))?;
        let result = if self.api == Api::Responses {
            // Negotiate remote compaction optimistically. Unsupported Responses
            // endpoints transparently fall back to local handoff generation.
            match remote::summarize(self, tools, snapshot.clone(), prefix) {
                Ok(result) => Ok(result),
                Err(remote_error) if !tools.cancelled() => {
                    let users = tools.context.borrow().user_texts()?;
                    local::summarize(self, tools, snapshot, mode, users).map_err(|local_error| {
                        anyhow::anyhow!(
                            "Remote compaction unavailable ({remote_error:#}); local compaction failed: {local_error:#}"
                        )
                    })
                }
                Err(error) => Err(error),
            }
        } else {
            let users = tools.context.borrow().user_texts()?;
            local::summarize(self, tools, snapshot, mode, users)
        };
        let (items, reply) = match result {
            Ok(result) => result,
            Err(error) => {
                progress(Progress::Compaction("Context compaction failed"))?;
                return Err(error.context("Automatic context compaction failed"));
            }
        };
        usage(reply.usage, reply.estimated_output())?;
        ensure!(!tools.cancelled(), "Stopped by user");
        tools.context.borrow_mut().ingest(
            &Message::Checkpoint {
                endpoint: self.endpoint.to_string(),
                model: self.model.clone(),
                items,
            },
            &[],
        )?;
        progress(Progress::Compaction("Context automatically compacted"))
    }
}

pub(super) fn overflow(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    [
        "context length",
        "context_length_exceeded",
        "context window",
        "maximum context",
        "too many input tokens",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Response, Server};

    #[test]
    fn exact_limits_and_optional_post_turn_use_the_active_window() {
        let mut config = Config::default();
        let settings = ModelSettings::default();
        let policy = Policy::new(&config, &settings);
        let window = |active| Window {
            active,
            prefill: Some(95_000),
            observed: true,
        };
        assert!(!policy.due(window(95_999), false));
        assert!(policy.due(window(96_000), false));
        assert!(!policy.due(window(96_000), true));
        config.model_auto_compact_token_limit_scope = AutoCompactScope::BodyAfterPrefix;
        config.model_auto_compact_token_limit = std::num::NonZeroU64::new(1000);
        config.model_post_turn_compact_threshold_percent = 50;
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(window(95_999), false));
        assert!(policy.due(window(96_000), false));
        assert!(!policy.due(window(60_799), true));
        assert!(policy.due(window(60_800), true));
        config.model_auto_compact_token_limit = None;
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(window(121_599), false));
        assert!(policy.due(window(121_600), false));
    }

    #[test]
    fn global_limit_and_handoff_survive_two_restarts() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions", "models":["test"],
            "base_url":format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let config: Config = toml::from_str("model_auto_compact_token_limit = 5000").unwrap();
        let client = Llm::new(&provider, "test")
            .unwrap()
            .with_compaction(&config);
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            for text in ["original task", "next task", "last task"] {
                let mut tools = Tools::new(dir.path()).unwrap();
                tools
                    .context
                    .get_mut()
                    .attach(&dir.path().join("journal"))
                    .unwrap();
                let reply = client
                    .turn(
                        &[Message::User {
                            text: text.into(),
                            images: vec![],
                        }],
                        &tools,
                        |_, _| Ok(()),
                        |_| Ok(()),
                    )
                    .unwrap();
                assert_ne!(reply.text, "private summary");
            }
        });
        let respond = |text: &str, total: u64| {
            let mut request = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
            request.respond(Response::from_string(json!({"choices":[{"message":{"content":text}}], "usage":{"total_tokens":total}}).to_string())).unwrap();
            body["messages"].to_string()
        };
        assert!(respond("first answer", 5000).contains("original task"));
        let snapshot = respond("private summary", 6000);
        assert!(
            snapshot.contains("CONTEXT CHECKPOINT COMPACTION") && snapshot.contains("first answer")
        );
        assert!(!snapshot.contains("next task"));
        for history in [respond("second answer", 4999), respond("last answer", 5000)] {
            assert!(
                history.contains("original task")
                    && history.contains("private summary")
                    && history.contains("next task")
            );
            assert!(
                !history.contains("first answer")
                    && !history.contains("CONTEXT CHECKPOINT COMPACTION")
            );
        }
        worker.join().unwrap();
    }
}
