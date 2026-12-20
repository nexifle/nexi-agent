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
}

impl Policy {
    pub(super) fn new(config: &Config, settings: &ModelSettings) -> Self {
        let window = settings.context_window.map(|v| v.get());
        Self {
            limit: config.auto_compact_limit(window),
            scope: config.model_auto_compact_token_limit_scope,
            hard: crate::config::compact_safety_cap(window),
        }
    }

    pub(super) fn due(self, window: Window) -> bool {
        if window.active == 0 {
            return false;
        }
        let counted = match self.scope {
            AutoCompactScope::Total => window.active,
            AutoCompactScope::BodyAfterPrefix => window
                .active
                .saturating_sub(window.prefill.unwrap_or(window.active)),
        };
        counted >= self.limit || window.active >= self.hard
    }
}

/// The request a compaction rewrites: the static prefix every request of a turn
/// shares (instructions and tool schemas), the protocol mode used to summarize,
/// and whether the compaction runs after a completed answer.
pub(super) struct Rewrite<'a> {
    pub base: &'a Value,
    pub prefix: usize,
    pub mode: Tristate,
    pub post_turn: bool,
}
impl Llm {
    pub(crate) fn with_compaction(mut self, config: &Config) -> Self {
        self.policy = Policy::new(config, &self.settings);
        self
    }

    pub(super) fn auto_compact(
        &self,
        tools: &Tools,
        target: &Rewrite,
        progress: &mut dyn FnMut(Progress) -> Result<()>,
        usage: &mut dyn FnMut(Usage, u64) -> Result<()>,
        live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
    ) -> Result<()> {
        ensure!(!tools.cancelled(), "Stopped by user");
        let before = tools.context.borrow().window.active;
        progress(Progress::Compacting)?;
        let mut snapshot = target.base.clone();
        tools
            .context
            .borrow_mut()
            .project(self, tools, &mut snapshot)?;
        let result = if self.api == Api::Responses {
            // Negotiate remote compaction optimistically. Unsupported Responses
            // endpoints transparently fall back to local handoff generation.
            let mut remote_usage = Usage::default();
            let remote = remote::summarize(
                self,
                tools,
                snapshot.clone(),
                target.prefix,
                &mut |text, reported, output| {
                    remote_usage = reported;
                    live(text, reported, output)
                },
            );
            match remote {
                Ok((items, reply)) => {
                    usage(reply.usage, reply.estimated_output())?;
                    Ok(items)
                }
                Err(remote_error) if !tools.cancelled() => {
                    // Local live updates replace the remote request's snapshot.
                    if remote_usage != Usage::default() {
                        usage(remote_usage, 0)?;
                    }
                    let users = tools.context.borrow().user_texts()?;
                    local::summarize(self, tools, snapshot, target.mode, users, usage, live)
                        .map_err(|local_error| {
                            anyhow::anyhow!(
                                "Remote compaction unavailable ({remote_error:#}); local compaction failed: {local_error:#}"
                            )
                        })
                }
                Err(error) => Err(error),
            }
        } else {
            let users = tools.context.borrow().user_texts()?;
            local::summarize(self, tools, snapshot, target.mode, users, usage, live)
        };
        // A failure is reported by the caller: a required compaction adds the
        // context and fails the turn, an optional one keeps the finished answer.
        let items = result?;
        ensure!(!tools.cancelled(), "Stopped by user");
        let after = remaining(&self.api, target, &items);
        tools.context.borrow_mut().ingest(
            &Message::Checkpoint {
                endpoint: self.endpoint.to_string(),
                model: self.model.clone(),
                items,
            },
            &[],
        )?;
        progress(Progress::Compacted {
            before,
            after,
            post_turn: target.post_turn,
        })
    }
}

/// Estimated tokens of the request that follows a checkpoint: the static prefix
/// (instructions and tool schemas) plus the checkpoint items. Mandatory context
/// projected later is not counted, so this is a lower bound until the next
/// request reports its usage.
pub(super) fn remaining(api: &Api, target: &Rewrite, items: &[Value]) -> u64 {
    let key = api.input_key();
    let mut fixed = target.base.clone();
    if let Some(list) = fixed.get_mut(key).and_then(Value::as_array_mut) {
        list.truncate(target.prefix);
    }
    context::cost(&fixed).div_ceil(4)
        + items
            .iter()
            .map(|item| context::cost(item).div_ceil(4))
            .sum::<u64>()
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
    fn unified_threshold_honors_scope_and_hard_cap() {
        let mut config = Config::default();
        let settings = ModelSettings::default();
        let with_prefill = |active, prefill| Window {
            active,
            prefill: Some(prefill),
            observed: true,
        };

        // The default threshold is 75% of the 128K fallback window.
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(with_prefill(95_999, 95_000)));
        assert!(policy.due(with_prefill(96_000, 95_000)));

        // A percentage threshold drives both scopes identically.
        config.model_auto_compact_threshold_percent = Some(50);
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(with_prefill(63_999, 20_000)));
        assert!(policy.due(with_prefill(64_000, 20_000)));
        config.model_auto_compact_token_limit_scope = AutoCompactScope::BodyAfterPrefix;
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(with_prefill(83_999, 20_000)));
        assert!(policy.due(with_prefill(84_000, 20_000)));

        // Legacy files use the same scope and safety cap.
        config.model_auto_compact_threshold_percent = None;
        config.model_auto_compact_token_limit = std::num::NonZeroU64::new(1000);
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(with_prefill(95_999, 95_000)));
        assert!(policy.due(with_prefill(96_000, 95_000)));
        config.model_auto_compact_token_limit = None;
        let policy = Policy::new(&config, &settings);
        assert!(!policy.due(with_prefill(121_599, 95_000)));
        assert!(policy.due(with_prefill(121_600, 95_000)));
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
        let last_snapshot = respond("last summary", 1000);
        assert!(last_snapshot.contains("CONTEXT CHECKPOINT COMPACTION"));
        assert!(last_snapshot.contains("last answer"));
        worker.join().unwrap();
    }

    #[test]
    fn post_turn_compaction_reports_both_sides_of_the_boundary() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions", "models":["test"],
            "base_url":format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let config: Config = toml::from_str("model_auto_compact_threshold_percent = 50").unwrap();
        let client = Llm::new(&provider, "test")
            .unwrap()
            .with_compaction(&config);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = events.clone();
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut tools = Tools::new(dir.path()).unwrap();
            tools
                .context
                .get_mut()
                .attach(&dir.path().join("journal"))
                .unwrap();
            client
                .turn(
                    &[Message::User {
                        text: "first task".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        match event {
                            Progress::Compacting => seen.lock().unwrap().push("compacting".into()),
                            Progress::Compacted {
                                before,
                                after,
                                post_turn,
                            } => seen
                                .lock()
                                .unwrap()
                                .push(format!("compacted {before} {after} {post_turn}")),
                            _ => {}
                        }
                        Ok(())
                    },
                )
                .unwrap();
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
        // 70,000 tokens clear the unified 50% threshold (64,000), so the
        // optional maintenance runs after the finished answer.
        assert!(respond("first answer", 70_000).contains("first task"));
        let summary = respond("private summary", 1_000);
        assert!(summary.contains("CONTEXT CHECKPOINT COMPACTION"));
        worker.join().unwrap();
        let events = events.lock().unwrap().clone();
        let parts: Vec<Vec<&str>> = events
            .iter()
            .map(|e| e.split_whitespace().collect())
            .collect();
        assert_eq!(parts[0], ["compacting"]);
        assert_eq!(parts[1][..2], ["compacted", "70000"]);
        assert_eq!(parts[1][3], "true");
        let after: u64 = parts[1][2].parse().unwrap();
        assert!(after > 0 && after < 70_000, "{events:?}");
    }
    #[test]
    fn streamed_compaction_reports_live_usage_without_exposing_the_summary() {
        use crate::usage::Usage as ApiUsage;
        use std::sync::{Arc, Mutex};

        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions", "models":["test"],
            "base_url":format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let config: Config = toml::from_str("model_auto_compact_threshold_percent = 3").unwrap();
        let live = Arc::new(Mutex::new(
            Vec::<(String, Option<u64>, Option<u64>, u64)>::new(),
        ));
        let committed = Arc::new(Mutex::new(Vec::<ApiUsage>::new()));
        let seen_live = live.clone();
        let seen_committed = committed.clone();
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut tools = Tools::new(dir.path()).unwrap();
            tools
                .context
                .get_mut()
                .attach(&dir.path().join("journal"))
                .unwrap();
            let first = client
                .turn_with_usage(
                    &[Message::User {
                        text: "first task".into(),
                        images: vec![],
                    }],
                    &tools,
                    |_, _, _| Ok(()),
                    |_| Ok(()),
                    |_, _, _| Ok(()),
                )
                .unwrap();
            assert_eq!(first.text, "first answer");
            let client = client.with_compaction(&config);
            let second = client
                .turn_with_usage(
                    &[Message::User {
                        text: "second task".into(),
                        images: vec![],
                    }],
                    &tools,
                    |text, usage, output| {
                        seen_live.lock().unwrap().push((
                            text.to_owned(),
                            usage.input,
                            usage.output,
                            output,
                        ));
                        Ok(())
                    },
                    |_| Ok(()),
                    |kind, usage, _| {
                        assert_eq!(kind, RequestKind::Compaction);
                        seen_committed.lock().unwrap().push(usage);
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(second.text, "second answer");
        });
        let respond = |text: &str, input: u64, output: u64, total: u64| {
            let mut request = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
            request
                .respond(Response::from_string(
                    json!({
                        "choices":[{"message":{"content":text}}],
                        "usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":total}
                    })
                    .to_string(),
                ))
                .unwrap();
            body["messages"].to_string()
        };
        assert!(respond("first answer", 4_000, 1_000, 5_000).contains("first task"));
        // Lowering the threshold between turns triggers compaction before the next prompt.
        let mut compaction = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_reader(compaction.as_reader()).unwrap();
        assert!(
            body["messages"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        compaction
            .respond(
                Response::from_string(concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"private \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"summary\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4500,\"completion_tokens\":20,\"total_tokens\":4520}}\n\n",
                    "data: [DONE]\n\n",
                ))
                .with_header(
                    tiny_http::Header::from_bytes(
                        &b"Content-Type"[..],
                        &b"text/event-stream"[..],
                    )
                    .unwrap(),
                ),
            )
            .unwrap();
        assert!(respond("second answer", 1_000, 10, 1_010).contains("private summary"));
        worker.join().unwrap();
        let live = live.lock().unwrap().clone();
        assert!(live.len() >= 2, "{live:?}");
        assert!(
            live.iter().all(|(text, _, _, _)| text.is_empty()),
            "{live:?}"
        );
        assert!(
            live.windows(2).any(|pair| pair[0].3 < pair[1].3),
            "live output estimate should grow while the summary streams: {live:?}"
        );
        let last = live.last().unwrap();
        assert_eq!(last.1, Some(4_500));
        assert_eq!(last.2, Some(20));
        let committed = committed.lock().unwrap().clone();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].input, Some(4_500));
        assert_eq!(committed[0].output, Some(20));
        assert_eq!(committed[0].total, Some(4_520));
    }

    #[test]
    fn commits_reported_remote_usage_before_local_fallback() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"responses", "models":["test"],
            "base_url":format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let client = Llm::new(&provider, "test").unwrap();
            let base = json!({"model":"test","input":[],"stream":true});
            let events = std::cell::RefCell::new(Vec::new());
            client
                .auto_compact(
                    &tools,
                    &Rewrite {
                        base: &base,
                        prefix: 0,
                        mode: Tristate::Auto,
                        post_turn: false,
                    },
                    &mut |_| Ok(()),
                    &mut |usage, output| {
                        events.borrow_mut().push(("commit", usage, output));
                        Ok(())
                    },
                    &mut |text, usage, output| {
                        assert!(text.is_empty());
                        events.borrow_mut().push(("live", usage, output));
                        Ok(())
                    },
                )
                .unwrap();
            events.into_inner()
        });
        let receive = || {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
        };
        let mut remote = receive();
        let body: Value = serde_json::from_reader(remote.as_reader()).unwrap();
        assert_eq!(
            body["input"].as_array().unwrap().last().unwrap()["type"],
            "compaction_trigger"
        );
        remote
            .respond(Response::from_string(
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":7}}}\n\n",
            ))
            .unwrap();
        let mut local = receive();
        let body: Value = serde_json::from_reader(local.as_reader()).unwrap();
        assert!(
            body["input"]
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        local
            .respond(Response::from_string(concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"private summary\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":120,\"output_tokens\":9}}}\n\n",
            )))
            .unwrap();
        let events = worker.join().unwrap();
        let remote_usage = Usage {
            input: Some(100),
            output: Some(7),
            total: Some(107),
            cached: None,
        };
        let local_usage = Usage {
            input: Some(120),
            output: Some(9),
            total: Some(129),
            cached: None,
        };
        assert_eq!(
            events[..2],
            [("live", remote_usage, 0), ("commit", remote_usage, 0)]
        );
        assert!(events[2..].iter().any(|(kind, _, _)| *kind == "live"));
        assert_eq!(events.last(), Some(&("commit", local_usage, 0)));
    }

    #[test]
    fn commits_local_usage_when_compaction_returns_tool_calls() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions", "models":["test"],
            "base_url":format!("http://{}/v1", server.server_addr())
        }))
        .unwrap();
        let worker = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let client = Llm::new(&provider, "test").unwrap();
            let base = json!({"model":"test","messages":[]});
            let mut committed = Vec::new();
            let mut progress = Vec::new();
            let error = client
                .auto_compact(
                    &tools,
                    &Rewrite {
                        base: &base,
                        prefix: 0,
                        mode: Tristate::Disabled,
                        post_turn: false,
                    },
                    &mut |event| {
                        progress.push(event);
                        Ok(())
                    },
                    &mut |usage, output| {
                        committed.push((usage, output));
                        Ok(())
                    },
                    &mut |_, _, _| Ok(()),
                )
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "The compaction request returned tool calls"
            );
            assert!(matches!(progress.as_slice(), [Progress::Compacting]));
            assert_eq!(
                committed,
                [(
                    Usage {
                        input: Some(120),
                        output: Some(9),
                        total: Some(129),
                        cached: None,
                    },
                    0
                )]
            );
        });
        let response = json!({
            "choices":[{"message":{"tool_calls":[{
                "id":"call-1","type":"function","function":{"name":"shell","arguments":"{}"}
            }]}}],
            "usage":{"prompt_tokens":120,"completion_tokens":9,"total_tokens":129}
        });
        server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
            .respond(Response::from_string(response.to_string()))
            .unwrap();
        worker.join().unwrap();
    }
}
