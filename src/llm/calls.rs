//! Assemble a complete provider turn before allowing any side effects.
use super::{
    Api, context,
    tools::{MailOutcome, Tools},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

/// Progress is local to the transcript. Never forward file contents or tool output.
#[derive(Debug, PartialEq)]
pub enum Progress {
    Compaction(&'static str),
    Commentary(String),
    Steered {
        reply: Option<String>,
        ids: Vec<u64>,
    },
    Superseded,
    Retrying(String),
    Started {
        name: String,
        target: String,
    },
    Finished {
        error: Option<String>,
        name: Option<&'static str>,
        target: Option<String>,
    },
    /// Incoming team mail outside `wait_agent`. Contains only a sanitized
    /// sender and status summary, never raw message body content.
    Received(String),
    /// Incoming subagent completion mail outside `wait_agent`. Contains only a
    /// sanitized sender summary, never raw message body content.
    Completed(String),
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
pub(super) struct Calls {
    chat: BTreeMap<u64, Call>,
    output: Vec<Value>,
    reasoning: String,
}

fn prepare_reads(
    root: &std::path::Path,
    extra_read_root: Option<&std::path::Path>,
    calls: &[Call],
) -> Vec<Option<super::tools::PreparedRead>> {
    // Each workspace snapshot can hold up to 32 MiB. Any other tool is a barrier.
    let count = calls
        .iter()
        .take(4)
        .take_while(|call| call.name == "read")
        .count();
    if count < 2 {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let jobs: Vec<_> = calls[..count]
            .iter()
            .map(|call| {
                std::thread::Builder::new().spawn_scoped(scope, move || {
                    Tools::prepare_read(root, extra_read_root, &call.arguments)
                })
            })
            .collect();
        // Keep one slot per call. On spawn or worker failure, use the normal serial path.
        jobs.into_iter()
            .map(|job| job.ok().and_then(|j| j.join().ok().flatten()))
            .collect()
    })
}

impl Calls {
    pub fn chat_delta(&mut self, part: &Value) {
        if let Some(text) = part["reasoning_content"].as_str() {
            self.reasoning.push_str(text)
        }
        if let Some(items) = part["tool_calls"].as_array() {
            for (pos, item) in items.iter().enumerate() {
                let index = item["index"].as_u64().unwrap_or(pos as u64);
                let call = self.chat.entry(index).or_default();
                call.id.push_str(item["id"].as_str().unwrap_or_default());
                let function = &item["function"];
                call.name
                    .push_str(function["name"].as_str().unwrap_or_default());
                call.arguments
                    .push_str(function["arguments"].as_str().unwrap_or_default());
            }
        }
    }

    pub fn finished_item(&mut self, item: &Value) {
        self.output.push(item.clone());
    }

    pub fn collect(&mut self, api: Api, body: &Value) {
        match api {
            Api::ChatCompletions => self.chat_delta(&body["choices"][0]["message"]),
            Api::Responses => {
                if let Some(items) = body["output"].as_array()
                    && !items.is_empty()
                {
                    self.output.clone_from(items);
                }
            }
        }
    }

    pub fn pending(&self) -> bool {
        !self.chat.is_empty() || self.output.iter().any(|v| v["type"] == "function_call")
    }

    pub fn run(
        self,
        api: Api,
        tools: &Tools,
        body: &mut Value,
        text: &str,
        parallel: bool,
        mut notify: impl FnMut(Progress) -> Result<()>,
    ) -> Result<(Vec<context::Observation>, Vec<super::tools::Steer>)> {
        let calls: Vec<Call> = match api {
            Api::ChatCompletions => self.chat.into_values().collect(),
            Api::Responses => self
                .output
                .iter()
                .filter(|v| v["type"] == "function_call")
                .map(|v| Call {
                    id: v["call_id"].as_str().unwrap_or_default().into(),
                    name: v["name"].as_str().unwrap_or_default().into(),
                    arguments: v["arguments"].as_str().unwrap_or_default().into(),
                })
                .collect(),
        };
        // Streaming can split function names across deltas. Only apply the
        // workspace batch limit once all names have been assembled.
        let workspace_calls = calls
            .iter()
            .filter(|c| {
                !matches!(
                    c.name.as_str(),
                    "spawn_agent"
                        | "list_agents"
                        | "send_message"
                        | "wait_agent"
                        | "list_models"
                        | "stop_agent"
                )
            })
            .count();
        ensure!(workspace_calls <= 32, "Too many workspace tool calls");
        let mut ids = HashSet::new();
        ensure!(
            calls
                .iter()
                .all(|c| !c.id.is_empty() && !c.name.is_empty() && ids.insert(&c.id)),
            "Invalid or duplicate tool call"
        );
        let key = api.input_key();
        let messages = body[key]
            .as_array_mut()
            .context("Expected a message list")?;
        match api {
            Api::ChatCompletions => {
                let items: Vec<_> = calls
                    .iter()
                    .map(|c| {
                        json!({"type":"function","id":c.id,
                           "function":{"name":c.name,"arguments":c.arguments}})
                    })
                    .collect();
                let mut message = json!({"role":"assistant","content":text,"tool_calls":items});
                if !self.reasoning.is_empty() {
                    message["reasoning_content"] = json!(self.reasoning)
                }
                messages.push(message);
            }
            Api::Responses => messages.extend(self.output),
        }
        if !text.trim().is_empty() {
            notify(Progress::Commentary(text.to_owned()))?;
        }
        let mut images = Vec::new();
        let mut observations = Vec::new();
        let mut steered = Vec::new();
        let mut prepared = Vec::new().into_iter();
        let mut batch_revision = 0;
        for (index, call) in calls.iter().enumerate() {
            if let Some(member) = &tools.member {
                member.check()?;
            }
            // Complete the wire batch without executing unstarted calls after
            // cancellation or once the user has submitted a steering message.
            let skip = if tools.cancelled() {
                Some(("interrupted", "Not executed: interrupted by user", true))
            } else {
                if steered.is_empty() {
                    steered = tools.take_steers();
                }
                (!steered.is_empty()).then_some((
                    "skipped",
                    "Not executed: skipped due to user steering message",
                    false,
                ))
            };
            if let Some((kind, message, failed)) = skip {
                messages.push(match api {
                    Api::ChatCompletions => {
                        json!({"role":"tool","tool_call_id":call.id,"content":message})
                    }
                    Api::Responses => {
                        json!({"type":"function_call_output","call_id":call.id,"output":message})
                    }
                });
                observations.push(context::Observation::capture(
                    tools,
                    kind,
                    &Value::Null,
                    failed,
                    None,
                    tools.revision().load(std::sync::atomic::Ordering::SeqCst),
                ));
                continue;
            }
            let field = match call.name.as_str() {
                "exec" => "command",
                "context_recall" => "ref",
                "context_record" => "entity",
                "spawn_agent" => "name",
                "send_message" | "stop_agent" => "to",
                _ => "path",
            };
            let args: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
            notify(Progress::Started {
                name: call.name.clone(),
                target: match call.name.as_str() {
                    "list_agents" | "wait_agent" => "team".into(),
                    "list_models" => "models".into(),
                    _ => args[field].as_str().unwrap_or_default().to_owned(),
                },
            })?;
            // Keep Started/Finished paired: the transcript marks the last
            // started action as finished. Only snapshot I/O runs ahead.
            if prepared.len() == 0 {
                batch_revision = tools.revision().load(std::sync::atomic::Ordering::SeqCst);
                if parallel {
                    prepared = prepare_reads(
                        &tools.root,
                        tools.extra_read_root.as_deref(),
                        &calls[index..],
                    )
                    .into_iter();
                }
            }
            let (result, exit, mail) = match prepared.next().flatten() {
                Some(source) => (
                    tools.finish_read(&call.id, args.clone(), source),
                    None,
                    None,
                ),
                None => tools.execute(&call.id, &call.name, &call.arguments, index),
            };
            let mut observation = context::Observation::capture(
                tools,
                &call.name,
                &args,
                result.is_error(),
                exit,
                batch_revision,
            );
            observation.images = result.images().len();
            observations.push(observation);
            let error = result.is_error().then(|| {
                if call.name == "exec" {
                    if let Some(code) = exit {
                        return format!("Command failed (exit code {code})");
                    }
                    return "Command failed".to_owned();
                }
                match call.name.as_str() {
                    "read" => match result.content().split(':').next() {
                        Some("AGT_READ_NOT_FOUND") => "Not found",
                        Some("AGT_READ_OUTSIDE_WORKSPACE" | "AGT_READ_UNSAFE_PATH") => {
                            "Path blocked"
                        }
                        Some("AGT_READ_IS_DIRECTORY") => "Is a directory",
                        Some("AGT_READ_FORBIDDEN") => "Access denied",
                        Some("AGT_READ_BINARY") => "Binary file",
                        Some("AGT_READ_LIMIT_EXCEEDED") => "Read limit exceeded",
                        _ => "Read failed",
                    },
                    "write" => "Write failed",
                    "edit" => "Edit failed",
                    _ => "Failed",
                }
                .to_owned()
            });
            let (name, target) = if error.is_some() {
                (None, None)
            } else {
                match mail {
                    Some(MailOutcome::Received(summary)) => (Some("receive_mail"), Some(summary)),
                    Some(MailOutcome::Completed(summary)) => {
                        (Some("complete_agent"), Some(summary))
                    }
                    Some(MailOutcome::Empty) => (None, Some("team · no updates".into())),
                    None => (None, None),
                }
            };
            notify(Progress::Finished {
                error,
                name,
                target,
            })?;
            let message = match api {
                Api::ChatCompletions => {
                    json!({"role":"tool","tool_call_id":call.id,"content":result.content()})
                }
                Api::Responses => {
                    json!({"type":"function_call_output","call_id":call.id,"output":result.content()})
                }
            };
            messages.push(message);
            for image in result.images() {
                let url = format!(
                    "data:{};base64,{}",
                    image.media_type(),
                    STANDARD.encode(image.bytes())
                );
                images.push(match api {
                    Api::ChatCompletions => json!({"type":"image_url","image_url":{"url":url}}),
                    Api::Responses => json!({"type":"input_image","image_url":url}),
                });
            }
        }
        if !images.is_empty() {
            messages.push(json!({"role":"user","content":images}))
        }
        Ok((observations, steered))
    }
}

pub(super) fn definitions(api: Api, tools: &Tools, fallback: Option<&str>) -> Value {
    Value::Array(
        tools
            .specs()
            .map(|spec| {
                json!({
                    "name":spec.name(),
                    "description":spec.description(),
                    "parameters":spec.input_schema()
                })
            })
            .chain(context::definitions())
            .chain(tools.member.iter().flat_map(|_| crate::team::definitions()))
            .map(|mut function| {
                if let Some(prompt) = fallback {
                    function["description"] = json!(format!(
                        "{}\n{prompt}",
                        function["description"].as_str().unwrap()
                    ));
                }
                match api {
                    Api::ChatCompletions => json!({"type":"function","function":function}),
                    Api::Responses => {
                        function["type"] = json!("function");
                        function["strict"] = json!(false);
                        function
                    }
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Provider, llm::Llm};
    use std::time::Duration;
    use tiny_http::{Response, Server};

    #[test]
    fn continues_beyond_twelve_rounds_and_reports_real_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        std::fs::write(dir.path().join("note"), "data").unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions","base_url":format!("http://{}/v1",server.server_addr()),
            "models":["test"]
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let reply = client
                .turn(
                    &[],
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });
        for round in 0..=14 {
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(body["messages"].as_array().unwrap().len(), 2 + round * 2);
            let message = if round == 14 {
                json!({"content":"Done"})
            } else {
                let path = if round == 0 { "missing" } else { "note" };
                json!({"content":if round==0 {"Checking files"} else {""},
                       "tool_calls":[{"id":format!("call-{round}"),"type":"function",
                       "function":{"name":"read","arguments":json!({"path":path}).to_string()}}]})
            };
            req.respond(Response::from_string(
                json!({"choices":[{"message":message}],
                "usage":{"total_tokens":2}})
                .to_string(),
            ))
            .unwrap();
        }
        let (reply, events) = worker.join().unwrap();
        assert_eq!(reply.text, "Done");
        assert_eq!(reply.usage.total, Some(2));
        assert_eq!(events.len(), 29);
        assert_eq!(events[0], Progress::Commentary("Checking files".into()));
        assert_eq!(
            events[1],
            Progress::Started {
                name: "read".into(),
                target: "missing".into()
            }
        );
        assert_eq!(
            events[2],
            Progress::Finished {
                error: Some("Not found".into()),
                name: None,
                target: None,
            }
        );
        assert_eq!(
            events[28],
            Progress::Finished {
                error: None,
                name: None,
                target: None,
            }
        );
    }

    #[test]
    fn reads_run_ahead_only_within_a_bounded_batch() {
        for parallel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let path = dir.path().join("file");
            std::fs::write(&path, "before").unwrap();
            let mut calls = Calls::default();
            for i in 0..5 {
                calls.finished_item(&json!({"type":"function_call","call_id":i.to_string(),
                    "name":"read","arguments":r#"{"path":"file"}"#}));
            }
            let mut body = json!({"input":[]});
            let mut events = Vec::new();
            let (_, steered) = calls
                .run(Api::Responses, &tools, &mut body, "", parallel, |event| {
                    events.push(event);
                    // Change the file between reporting the first and second calls.
                    if events.len() == 2 {
                        std::fs::write(&path, "after")?;
                    }
                    Ok(())
                })
                .unwrap();
            assert!(steered.is_empty());
            assert_eq!(events.len(), 10);
            for i in 0..5 {
                assert!(matches!(events[2 * i], Progress::Started { .. }));
                assert_eq!(
                    events[2 * i + 1],
                    Progress::Finished {
                        error: None,
                        name: None,
                        target: None,
                    }
                );
                let result = &body["input"][5 + i];
                assert_eq!(result["call_id"], i.to_string());
                let expected = if i == 0 || (parallel && i < 4) {
                    "before"
                } else {
                    "after"
                };
                assert!(result["output"].as_str().unwrap().contains(expected));
            }
        }
    }

    #[test]
    fn writes_separate_read_batches_and_parallel_revisions_support_edits() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for (id, name) in ["read", "read", "write", "read", "read"].iter().enumerate() {
            let mut args = json!({"path":"file"});
            if *name == "write" {
                args["content"] = json!("created\n");
            }
            calls.finished_item(&json!({"type":"function_call","call_id":id.to_string(),
                "name":name,"arguments":args.to_string()}));
        }
        let mut body = json!({"input":[]});
        let mut errors = Vec::new();
        let (observations, steered) = calls
            .run(Api::Responses, &tools, &mut body, "", true, |event| {
                if let Progress::Finished { error, .. } = event {
                    errors.push(error);
                }
                Ok(())
            })
            .unwrap();
        assert!(steered.is_empty());
        assert_eq!(
            errors,
            [
                Some("Not found".into()),
                Some("Not found".into()),
                None,
                None,
                None
            ]
        );
        assert_eq!(observations.len(), 5);
        let output = body["input"][9]["output"].as_str().unwrap();
        let rev = output
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Revision: ")
            .unwrap();
        let args = json!({"path":"file","rev":rev,"edits":[{"op":"replace","range":[1,1],"text":"edited"}]});
        let (result, _, _) = tools.execute("edit-id", "edit", &args.to_string(), 0);
        assert!(!result.is_error(), "{}", result.content());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("file")).unwrap(),
            "edited\n"
        );
    }

    #[test]
    fn duplicate_ids_reject_the_entire_batch() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        let item = json!({"type":"function_call","call_id":"same","name":"write",
            "arguments":r#"{"path":"file","content":"hello"}"#});
        calls.finished_item(&item);
        calls.finished_item(&item);
        let mut body = json!({"input":[]});
        assert!(
            calls
                .run(Api::Responses, &tools, &mut body, "", true, |_| Ok(()))
                .is_err()
        );
        assert!(!dir.path().join("file").exists());
    }

    #[test]
    fn tool_descriptions_can_carry_the_workspace_for_both_apis() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let prompt = tools.instructions();
        for api in [Api::ChatCompletions, Api::Responses] {
            let specs = definitions(api, &tools, Some(&prompt));
            for spec in specs.as_array().unwrap() {
                let function = spec.get("function").unwrap_or(spec);
                assert!(function["description"].as_str().unwrap().contains(&prompt));
            }
        }
    }

    #[test]
    fn round_trip_both_protocols_and_stream_modes() {
        for chat in [true, false] {
            for stream in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let tools = Tools::new(dir.path()).unwrap();
                let server = Server::http("127.0.0.1:0").unwrap();
                let api = if chat {
                    "chat-completions"
                } else {
                    "responses"
                };
                let provider:Provider=serde_json::from_value(json!({
                    "api":api,"base_url":format!("http://{}/v1",server.server_addr()),"models":["test"],
                    "settings":{"test":{
                        "capabilities":{"tool_calling":"disabled","streaming":if stream{"enabled"}else{"disabled"}},
                        "advanced":{"extra_params":{"tool_choice":"none"}}
                    }}
                })).unwrap();
                let client = Llm::new(&provider, "test").unwrap();
                let worker =
                    std::thread::spawn(move || client.turn(&[], &tools, |_, _| Ok(()), |_| Ok(())));
                let receive = || {
                    let mut req = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    assert_eq!(body["tools"].as_array().unwrap().len(), 6);
                    let prompt = if chat {
                        &body["messages"][1]["content"]
                    } else {
                        &body["input"][0]["content"]
                    };
                    assert!(
                        prompt
                            .as_str()
                            .unwrap()
                            .contains(dir.path().canonicalize().unwrap().to_str().unwrap())
                    );
                    assert_eq!(body["tool_choice"], "auto");
                    assert_eq!(body["stream"] == true, stream);
                    (req, body)
                };
                let (req, body) = receive();
                let args = r#"{"path":"file","content":"hello"}"#;
                let response = if chat {
                    assert_eq!(body["tools"][0]["function"]["name"], "read");
                    let mut call = json!({"index":0,"id":"c1","type":"function","function":{"name":"write","arguments":args}});
                    if stream {
                        call["function"]["arguments"] = json!(&args[..5]);
                        let first = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
                        let last = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":&args[5..]}}]},"finish_reason":"tool_calls"}],"usage":{"total_tokens":3}});
                        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")
                    } else {
                        json!({"choices":[{"message":{"tool_calls":[call]}}],"usage":{"total_tokens":3}}).to_string()
                    }
                } else {
                    assert_eq!(body["tools"][0]["name"], "read");
                    let response = json!({"output":[{"type":"function_call","call_id":"c1","name":"write","arguments":args}],"usage":{"total_tokens":3}});
                    if stream {
                        format!(
                            "event: response.completed\ndata: {}\n\n",
                            json!({"response":response})
                        )
                    } else {
                        response.to_string()
                    }
                };
                req.respond(Response::from_string(response)).unwrap();
                let (req, body) = receive();
                assert_eq!(std::fs::read(dir.path().join("file")).unwrap(), b"hello");
                let final_reply = if chat {
                    assert_eq!(body["messages"][3]["tool_call_id"], "c1");
                    json!({"choices":[{"message":{"content":"done"}}],"usage":{"total_tokens":4}})
                } else {
                    assert_eq!(body["input"][2]["call_id"], "c1");
                    assert_eq!(body["input"][2]["type"], "function_call_output");
                    json!({"output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}],"usage":{"total_tokens":4}})
                };
                req.respond(Response::from_string(final_reply.to_string()))
                    .unwrap();
                let reply = worker.join().unwrap().unwrap();
                assert_eq!(reply.text, "done");
                assert_eq!(reply.usage.total, Some(4));
            }
        }
    }

    #[test]
    fn high_usage_compacts_complete_tool_round_before_delivering_steers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note"), "hello").unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api":"chat-completions","base_url":format!("http://{}/v1", server.server_addr()),
            "models":["test"],
            "settings":{"test":{"context_window":200000,"max_output_tokens":128000}}
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let steers = tools.steers.clone();
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let incoming = [crate::llm::Message::User {
                text: "start".into(),
                images: vec![],
            }];
            let reply = client
                .turn(
                    &incoming,
                    &tools,
                    |_, _| Ok(()),
                    |event| {
                        events.push(event);
                        Ok(())
                    },
                )
                .unwrap();
            (reply, events)
        });
        let receive = || {
            server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap()
        };

        // The provider reports a full window even though the history fits.
        receive()
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"tool_calls":[{
                        "id":"c1","type":"function",
                        "function":{"name":"read","arguments":r#"{"path":"note"}"#}
                    }]}}],
                    "usage":{"prompt_tokens":199000,"completion_tokens":1000,"total_tokens":200000}
                })
                .to_string(),
            ))
            .unwrap();

        // Queue a steer while the private handoff is being generated.
        let mut req2 = receive();
        let snapshot: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert!(snapshot.to_string().contains("hello"));
        assert!(
            snapshot
                .to_string()
                .contains("CONTEXT CHECKPOINT COMPACTION")
        );
        steers
            .lock()
            .unwrap()
            .pending
            .push(super::super::tools::Steer {
                id: 7,
                prompt: crate::chat::Prompt {
                    text: "follow up".into(),
                    ..Default::default()
                },
            });
        req2.respond(Response::from_string(
            json!({
                "choices":[{"message":{"content":"intermediate"}}],
                "usage":{"prompt_tokens":169000,"completion_tokens":1000,"total_tokens":170000}
            })
            .to_string(),
        ))
        .unwrap();

        let mut request = receive();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        assert!(
            !body.contains("hello")
                && body.contains("intermediate")
                && body.contains("follow up")
                && body.contains("Another language model")
        );
        request
            .respond(Response::from_string(
                json!({
                    "choices":[{"message":{"content":"final"}}],
                    "usage":{"prompt_tokens":169000,"completion_tokens":1000,"total_tokens":170000}
                })
                .to_string(),
            ))
            .unwrap();

        let (reply, events) = worker.join().unwrap();
        assert_eq!(reply.text, "final");
        assert!(events.iter().any(|event| matches!(
            event, Progress::Steered { ids, .. } if ids == &[7]
        )));
    }

    #[test]
    fn team_progress_targets_and_list_models_batch_exemption() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for i in 0..34 {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": format!("m-{i}"),
                "name": "list_models",
                "arguments": "{}"
            }));
        }
        calls.finished_item(&json!({
            "type": "function_call",
            "call_id": "s-1",
            "name": "send_message",
            "arguments": r#"{"to":"supervisor/worker","message":"hi"}"#
        }));
        let mut body = json!({"input": []});
        let mut started = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", false, |event| {
                if let Progress::Started { name, target } = event {
                    started.push((name, target));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(started.len(), 35);
        assert_eq!(started[0], ("list_models".into(), "models".into()));
        assert_eq!(
            started[34],
            ("send_message".into(), "supervisor/worker".into())
        );
    }

    #[test]
    fn wait_agent_progress_reports_mail_empty_and_errors() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "responses",
            "base_url": format!("http://{}/v1", server.server_addr()),
            "models": ["test"]
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();

        let run_wait = |tools: &Tools, arguments: &str| -> (Vec<Progress>, String) {
            let mut calls = Calls::default();
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": "w-1",
                "name": "wait_agent",
                "arguments": arguments
            }));
            let mut body = json!({"input": []});
            let mut events = Vec::new();
            calls
                .run(Api::Responses, tools, &mut body, "", false, |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap();
            let output = body["input"][1]["output"].as_str().unwrap().to_owned();
            (events, output)
        };

        // Without a member, wait_agent reports Failed / Unknown tool.
        let bare_tools = Tools::new(dir.path()).unwrap();
        let (events, output) = run_wait(&bare_tools, "{}");
        assert_eq!(output, "Unknown tool");
        assert_eq!(
            events,
            vec![
                Progress::Started {
                    name: "wait_agent".into(),
                    target: "team".into(),
                },
                Progress::Finished {
                    error: Some("Failed".into()),
                    name: None,
                    target: None,
                },
            ]
        );

        let team = crate::team::Team::new(client, dir.path().into());
        let mut tools = Tools::new(dir.path()).unwrap();
        tools.member = Some(team.root());

        // Invalid JSON emits Failed with the standard error message.
        let (events, output) = run_wait(&tools, "{");
        assert_eq!(output, "Invalid JSON arguments");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: Some("Failed".into()),
                name: None,
                target: None,
            }
        );

        // Non-object JSON matches list_agents (accepted as valid JSON by Tools::execute).
        let (list_out, _, _) = tools.execute("l-1", "list_agents", "[]", 0);
        let (wait_out, _, wait_outcome) = tools.execute("w-2", "wait_agent", "[]", 0);
        assert!(!list_out.is_error());
        assert!(!wait_out.is_error());
        assert_eq!(wait_out.content(), crate::team::NO_MAIL_UPDATES);
        assert_eq!(wait_outcome, Some(MailOutcome::Empty));

        // Empty wait_agent transitions target to "team · no updates".
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, crate::team::NO_MAIL_UPDATES);
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: None,
                target: Some("team · no updates".into()),
            }
        );

        // Pending mail from a child rewrites name to "receive_mail" with summary only.
        team.root()
            .call("spawn_agent", &json!({"name": "rani", "task": "hold"}))
            .unwrap();
        let child_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("child request");
        team.send(Some(1), 0, "SECRET_MAIL_BODY").unwrap();
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, "From supervisor/rani · SECRET_MAIL_BODY");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("receive_mail"),
                target: Some("supervisor/rani".into()),
            }
        );

        // Clean completion from a child rewrites name to "complete_agent".
        team.root()
            .call("spawn_agent", &json!({"name": "bima", "task": "finish"}))
            .unwrap();
        let bima_req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("bima request");
        bima_req
            .respond(Response::from_string(
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "SECRET_DONE"}]}]})
                    .to_string(),
            ))
            .unwrap();
        let (events, output) = run_wait(&tools, "{}");
        assert_eq!(output, "From supervisor/bima · Result · SECRET_DONE");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("complete_agent"),
                target: Some("supervisor/bima".into()),
            }
        );

        // Mixed message + completion stays "receive_mail" with "(completed)" on the finisher.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[2].status != crate::team::Status::Idle {
            assert!(std::time::Instant::now() < deadline, "bima did not idle");
            std::thread::sleep(Duration::from_millis(5));
        }
        team.send(Some(0), 2, "finish again").unwrap();
        let bima_req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("bima second request");
        team.send(Some(1), 0, "still running").unwrap();
        bima_req2
            .respond(Response::from_string(
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "done 2"}]}]})
                    .to_string(),
            ))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[2].status != crate::team::Status::Idle {
            assert!(std::time::Instant::now() < deadline, "bima did not idle");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (events, _) = run_wait(&tools, "{}");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: None,
                name: Some("receive_mail"),
                target: Some("supervisor/rani, supervisor/bima (completed)".into()),
            }
        );

        // Closing the team while wait_agent is blocked produces Failed with no MailOutcome.
        let team_close = team.clone();
        let root_path = dir.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            let mut wait_tools = Tools::new(&root_path).unwrap();
            wait_tools.member = Some(team_close.root());
            let mut calls = Calls::default();
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": "w-3",
                "name": "wait_agent",
                "arguments": "{}"
            }));
            let mut body = json!({"input": []});
            let mut events = Vec::new();
            calls
                .run(Api::Responses, &wait_tools, &mut body, "", false, |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap();
            let output = body["input"][1]["output"].as_str().unwrap().to_owned();
            (events, output)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while team.snapshot(0)[0].status != crate::team::Status::Waiting {
            assert!(std::time::Instant::now() < deadline, "wait_agent stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
        team.close();
        let (events, output) = worker.join().unwrap();
        assert_eq!(output, "Agent stopped");
        assert_eq!(
            events[1],
            Progress::Finished {
                error: Some("Failed".into()),
                name: None,
                target: None,
            }
        );
        let _ = child_req.respond(Response::from_string(
            json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}]})
                .to_string(),
        ));
    }

    #[test]
    fn stop_agent_batch_exemption_and_progress_target() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let mut calls = Calls::default();
        for i in 0..34 {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": format!("stop-{i}"),
                "name": "stop_agent",
                "arguments": r#"{"to":"supervisor/worker"}"#
            }));
        }
        let mut body = json!({"input": []});
        let mut started = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", false, |event| {
                if let Progress::Started { name, target } = event {
                    started.push((name, target));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(started.len(), 34);
        assert_eq!(
            started[0],
            ("stop_agent".into(), "supervisor/worker".into())
        );
    }

    #[test]
    fn parallel_reads_mix_workspace_and_extra_read_root() {
        let ws = tempfile::tempdir().unwrap();
        let sess = tempfile::tempdir().unwrap();
        let agents = sess.path().join("agents");
        std::fs::create_dir(&agents).unwrap();
        std::fs::write(ws.path().join("note.txt"), "workspace body\n").unwrap();
        let detail = agents.join("worker-1.json");
        std::fs::write(&detail, "{\"outcome\":\"stopped\"}\n").unwrap();
        let escape = agents.join("../agents.json");
        std::fs::write(sess.path().join("agents.json"), "[]").unwrap();

        let mut tools = Tools::new(ws.path()).unwrap();
        tools.set_extra_read_root(agents);

        let mut calls = Calls::default();
        for (id, path) in [
            ("r-1", "note.txt".to_owned()),
            ("r-2", detail.to_string_lossy().into_owned()),
            ("r-3", escape.to_string_lossy().into_owned()),
        ] {
            calls.finished_item(&json!({
                "type": "function_call",
                "call_id": id,
                "name": "read",
                "arguments": json!({"path": path}).to_string()
            }));
        }
        let mut body = json!({"input": []});
        let mut errors = Vec::new();
        calls
            .run(Api::Responses, &tools, &mut body, "", true, |event| {
                if let Progress::Finished { error, .. } = event {
                    errors.push(error);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(errors, [None, None, Some("Path blocked".into())]);
        let ws_out = body["input"][3]["output"].as_str().unwrap();
        let detail_out = body["input"][4]["output"].as_str().unwrap();
        assert!(ws_out.contains("workspace body"));
        assert!(ws_out.starts_with("Revision: "), "{ws_out}");
        assert!(detail_out.contains("\"stopped\""), "{detail_out}");
        assert!(!detail_out.contains("Revision: "), "{detail_out}");
    }
}
