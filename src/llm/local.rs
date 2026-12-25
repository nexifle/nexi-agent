//! Local compaction uses a normal model request without publishing its output.
use super::*;

const SUMMARIZATION_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.
Do not call any tools and do not continue executing the task. Respond with plain text only.

Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue

Be concise, structured, and focused on helping the next LLM seamlessly continue the work.
";

const TOOL_FREE_SUMMARIZATION_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.
Tools are unavailable during compaction. Do not attempt any tool calls and do not continue executing the task. Respond with plain text only.

Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue

Be concise, structured, and focused on helping the next LLM seamlessly continue the work.
";

pub(super) const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";
const USER_MESSAGE_MAX_TOKENS: usize = 20_000;

#[allow(clippy::too_many_arguments, reason = "compaction callbacks and prefix")]
pub(super) fn summarize(
    client: &Llm,
    tools: &Tools,
    mut body: Value,
    prefix: usize,
    mode: Tristate,
    users: Vec<String>,
    usage: &mut dyn FnMut(Usage, u64) -> Result<()>,
    live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
) -> Result<Vec<Value>> {
    let api = client.api;
    let key = api.input_key();
    let mut prefix_only = body.clone();
    if let Some(list) = prefix_only.get_mut(key).and_then(Value::as_array_mut) {
        list.truncate(prefix);
    }
    let prefix_tokens = super::tokens::measure_value(&prefix_only).text_tokens;
    // Keep the same tool schemas as the original prefix (they may contain
    // instructions), but forbid tool calls while summarizing. If a provider
    // still returns tool calls, retry once with tools removed and tool history
    // flattened into plain text.
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    if has_tools {
        body["tool_choice"] = json!("none");
    } else if let Some(map) = body.as_object_mut() {
        map.remove("tool_choice");
    }
    body[key]
        .as_array_mut()
        .context("Expected a message list")?
        .push(api.user_message(SUMMARIZATION_PROMPT, &[]));
    let limit = client.max_retries;
    let mut retries = 0;
    let mut stripped_tools = false;
    let reply = loop {
        ensure!(!tools.cancelled(), "Stopped by user");
        if let Some(member) = &tools.member {
            member.check()?;
        }
        let mut calls = Calls::default();
        // The summary text must never reach the transcript, but its token usage
        // still drives the live footer counter while compaction is running.
        match client.request_once(
            &mut body,
            mode,
            &mut calls,
            |_, usage, output| live("", usage, output),
            |_| Ok(()),
            &tools.cancel,
        ) {
            Ok(reply) => {
                usage(reply.usage, reply.estimated_output())?;
                if calls.pending() {
                    if !stripped_tools && strip_tools_for_compaction(&mut body, api) {
                        stripped_tools = true;
                        retries = 0;
                        if let Some(list) = body[key].as_array_mut()
                            && let Some(last) = list.last_mut()
                        {
                            *last = api.user_message(TOOL_FREE_SUMMARIZATION_PROMPT, &[]);
                        }
                        continue;
                    }
                    bail!("The compaction request returned tool calls");
                }
                ensure!(
                    !reply.text.trim().is_empty(),
                    "The compaction request returned no summary"
                );
                break reply;
            }
            Err(error) if super::compact::overflow(&error) => {
                if !remove_oldest(body[key].as_array_mut().unwrap()) {
                    return Err(error);
                }
                retries = 0;
            }
            Err(error) => {
                let Some(delay) = retry::delay(&error, retries).filter(|_| retries < limit) else {
                    return Err(error);
                };
                retries += 1;
                let start = std::time::Instant::now();
                while let Some(left) = delay.checked_sub(start.elapsed()) {
                    ensure!(!tools.cancelled(), "Stopped by user");
                    std::thread::sleep(left.min(Duration::from_millis(25)));
                }
            }
        }
    };
    let input_limit = super::compact::effective_input_limit(&client.settings);
    let summary_tokens = super::tokens::text_tokens(&reply.text)
        .saturating_add(super::tokens::text_tokens(SUMMARY_PREFIX))
        .saturating_add(16);
    let remaining_room = input_limit
        .saturating_sub(prefix_tokens)
        .saturating_sub(summary_tokens);
    let max_user_tokens = (remaining_room / 2).min(USER_MESSAGE_MAX_TOKENS as u64) as usize;
    Ok(replacement(api, users, &reply.text, max_user_tokens))
}

// Remove tool configuration and flatten tool history into plain messages so a
// tool-free compaction retry stays valid on strict providers.
fn strip_tools_for_compaction(body: &mut Value, api: Api) -> bool {
    let mut changed = false;
    if let Some(map) = body.as_object_mut() {
        for field in ["tools", "tool_choice", "parallel_tool_calls"] {
            changed |= map.remove(field).is_some();
        }
    }
    if let Some(items) = body.get_mut(api.input_key()).and_then(Value::as_array_mut) {
        changed |= flatten_tool_history(items, api);
    }
    changed
}

fn format_tool_call_line(name: Option<&str>, arguments: Option<&str>) -> String {
    let label = name
        .filter(|s| !s.is_empty())
        .map_or_else(|| "[Tool call]".to_owned(), |n| format!("[Tool call: {n}]"));
    match arguments.filter(|s| !s.is_empty()) {
        Some(args) => format!("{label} {args}"),
        None => label,
    }
}

fn format_tool_result_block(label: Option<&str>, content: &Value) -> String {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let header = label.filter(|s| !s.is_empty()).map_or_else(
        || "[Tool result]".to_owned(),
        |l| format!("[Tool result: {l}]"),
    );
    format!("{header}\n{text}")
}

fn push_coalesced_text(
    out: &mut Vec<Value>,
    role: &str,
    text: String,
    sep: &str,
    pending: &mut Option<&'static str>,
) {
    let target_role = if role == "assistant" {
        "assistant"
    } else {
        "user"
    };
    if *pending == Some(target_role)
        && let Some(last) = out.last_mut()
        && let Some(existing) = last["content"].as_str()
    {
        last["content"] = json!(format!("{existing}{sep}{text}"));
    } else {
        out.push(json!({"role": target_role, "content": text}));
        *pending = Some(target_role);
    }
}

fn flatten_tool_history(items: &mut Vec<Value>, api: Api) -> bool {
    let mut changed = false;
    let mut call_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    let mut pending_coalesce: Option<&'static str> = None;

    for item in items.drain(..) {
        match api {
            Api::ChatCompletions => {
                if item["role"] == "assistant"
                    && let Some(tool_calls) = item.get("tool_calls").and_then(Value::as_array)
                {
                    changed = true;
                    pending_coalesce = None;
                    let mut parts = Vec::new();
                    if let Some(text) = item["content"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(text.to_owned());
                    }
                    for call in tool_calls {
                        let name = call["function"]["name"].as_str();
                        let args = call["function"]["arguments"].as_str();
                        if let (Some(id), Some(name)) = (
                            call["id"].as_str().filter(|s| !s.is_empty()),
                            name.filter(|s| !s.is_empty()),
                        ) {
                            call_names.insert(id.to_owned(), name.to_owned());
                        }
                        parts.push(format_tool_call_line(name, args));
                    }
                    let rendered = if parts.is_empty() {
                        "[Tool call]".to_owned()
                    } else {
                        parts.join("\n")
                    };
                    out.push(json!({"role": "assistant", "content": rendered}));
                } else if item["role"] == "tool" {
                    changed = true;
                    let id = item["tool_call_id"].as_str().filter(|s| !s.is_empty());
                    let label = id
                        .and_then(|id| call_names.get(id).map(String::as_str))
                        .or(id);
                    let block = format_tool_result_block(label, &item["content"]);
                    push_coalesced_text(&mut out, "user", block, "\n\n", &mut pending_coalesce);
                } else {
                    pending_coalesce = None;
                    out.push(item);
                }
            }
            Api::Responses => {
                if item["type"] == "reasoning" {
                    changed = true;
                } else if item["type"] == "function_call" {
                    changed = true;
                    let name = item["name"].as_str();
                    let args = item["arguments"].as_str();
                    if let (Some(id), Some(name)) = (
                        item["call_id"].as_str().filter(|s| !s.is_empty()),
                        name.filter(|s| !s.is_empty()),
                    ) {
                        call_names.insert(id.to_owned(), name.to_owned());
                    }
                    let line = format_tool_call_line(name, args);
                    push_coalesced_text(&mut out, "assistant", line, "\n", &mut pending_coalesce);
                } else if item["type"] == "function_call_output" {
                    changed = true;
                    let id = item["call_id"].as_str().filter(|s| !s.is_empty());
                    let label = id
                        .and_then(|id| call_names.get(id).map(String::as_str))
                        .or(id);
                    let block = format_tool_result_block(label, &item["output"]);
                    push_coalesced_text(&mut out, "user", block, "\n\n", &mut pending_coalesce);
                } else {
                    pending_coalesce = None;
                    out.push(item);
                }
            }
        }
    }

    *items = out;
    changed
}

// Trim only the request copy. Keep the system instructions and final compaction
// prompt, and never leave a tool result without its corresponding call.
fn remove_oldest(items: &mut Vec<Value>) -> bool {
    let first = usize::from(items.first().is_some_and(|item| item["role"] == "system"));
    if items.len() <= first + 1 {
        return false;
    }
    let item = items.remove(first);
    if item["tool_calls"].is_array() {
        while items[first]["role"] == "tool" {
            items.remove(first);
        }
    } else if item["type"] == "function_call"
        && let Some(index) = items
            .iter()
            .position(|v| v["type"] == "function_call_output" && v["call_id"] == item["call_id"])
    {
        items.remove(index);
    }
    true
}

fn replacement(api: Api, users: Vec<String>, summary: &str, mut remaining: usize) -> Vec<Value> {
    let mut items = Vec::new();
    for mut text in users.into_iter().rev() {
        if remaining == 0 {
            break;
        }
        if text
            .strip_prefix(SUMMARY_PREFIX)
            .is_some_and(|tail| tail.starts_with('\n'))
        {
            continue;
        }
        // Codex estimates each message separately at four bytes per token.
        // The truncation marker is outside the retained text budget.
        let tokens = text.len().div_ceil(4);
        if tokens > remaining {
            let half = remaining * 2;
            let removed =
                text.floor_char_boundary(half)..text.ceil_char_boundary(text.len() - half);
            text.replace_range(
                removed,
                &format!("…{} tokens truncated…", tokens - remaining),
            );
        }
        items.push(api.user_message(&text, &[]));
        remaining = remaining.saturating_sub(tokens);
    }
    items.reverse();
    items.push(api.user_message(&format!("{SUMMARY_PREFIX}\n{summary}"), &[]));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_recent_users_in_order_without_old_summaries() {
        let users = vec![
            "old".into(),
            "1234".into(),
            format!("{SUMMARY_PREFIX}\nprevious"),
            "a".into(),
        ];
        let items = replacement(Api::Responses, users, "new", 2);
        assert_eq!(
            items,
            vec![
                json!({"role":"user","content":"1234"}),
                json!({"role":"user","content":"a"}),
                json!({"role":"user","content":format!("{SUMMARY_PREFIX}\nnew")}),
            ]
        );
    }

    #[test]
    fn truncates_only_the_boundary_user_at_character_boundaries() {
        let users = vec!["old".into(), "a日middle本b".into(), "new".into()];
        let items = replacement(Api::ChatCompletions, users, "summary", 2);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["content"], "a…3 tokens truncated…b");
        assert_eq!(items[1]["content"], "new");
    }

    #[test]
    fn overflow_removes_chat_batch_but_not_system_or_prompt() {
        let system = json!({"role":"system","content":"instructions"});
        let prompt = Api::ChatCompletions.user_message(SUMMARIZATION_PROMPT, &[]);
        let mut items = vec![
            system.clone(),
            json!({"role":"assistant","tool_calls":[{"id":"a"},{"id":"b"}]}),
            json!({"role":"tool","tool_call_id":"a"}),
            json!({"role":"tool","tool_call_id":"b"}),
            prompt.clone(),
        ];
        assert!(remove_oldest(&mut items));
        assert!(!remove_oldest(&mut items));
        assert_eq!(items, vec![system, prompt]);
    }

    #[test]
    fn overflow_removes_only_the_matching_responses_output() {
        let call = |id| json!({"type":"function_call","call_id":id});
        let output = |id| json!({"type":"function_call_output","call_id":id});
        let prompt = Api::Responses.user_message(SUMMARIZATION_PROMPT, &[]);
        let mut items = vec![
            call("a"),
            call("b"),
            output("a"),
            output("b"),
            prompt.clone(),
        ];
        assert!(remove_oldest(&mut items));
        assert_eq!(items, vec![call("b"), output("b"), prompt]);
    }

    #[test]
    fn summarize_caps_retained_user_tokens_for_small_window() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["small"],
            "base_url": format!("http://{}/v1", server.server_addr()),
            "settings": { "small": { "context_window": 1000 } }
        }))
        .unwrap();
        let client = Llm::new(&provider, "small").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let body = json!({"model": "small", "messages": [{"role": "system", "content": "sys"}]});
        let users = vec!["u".repeat(10_000)];
        let worker = std::thread::spawn(move || {
            summarize(
                &client,
                &tools,
                body,
                1,
                Tristate::Disabled,
                users,
                &mut |_, _| Ok(()),
                &mut |_, _, _| Ok(()),
            )
        });
        let req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{"message": {"content": "short summary"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
            })
            .to_string(),
        ))
        .unwrap();
        let items = worker.join().unwrap().unwrap();
        let total_tokens: u64 = super::tokens::measure_items(&items).text_tokens;
        assert!(
            total_tokens < 1_000,
            "checkpoint exceeded 1000 tokens: {total_tokens}"
        );
        assert!(
            items.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("short summary")
        );
    }

    #[test]
    fn summarize_sets_tool_choice_none_while_keeping_tools() {
        for (api_name, key, tool_def) in [
            (
                "chat-completions",
                "messages",
                json!({"type": "function", "function": {"name": "read", "parameters": {}}}),
            ),
            (
                "responses",
                "input",
                json!({"type": "function", "name": "read", "parameters": {}}),
            ),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let provider: Provider = serde_json::from_value(json!({
                "api": api_name,
                "models": ["test"],
                "base_url": format!("http://{}/v1", server.server_addr()),
            }))
            .unwrap();
            let client = Llm::new(&provider, "test").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let body = json!({
                "model": "test",
                "tools": [tool_def],
                key: [{"role": "user", "content": "task"}],
            });
            let worker = std::thread::spawn(move || {
                summarize(
                    &client,
                    &tools,
                    body,
                    0,
                    Tristate::Disabled,
                    vec!["task".into()],
                    &mut |_, _| Ok(()),
                    &mut |_, _, _| Ok(()),
                )
            });
            let mut req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let received: Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(received["tool_choice"], "none");
            assert_eq!(received["tools"].as_array().unwrap().len(), 1);
            let prompt = received[key].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(prompt.contains("CONTEXT CHECKPOINT COMPACTION"));
            assert!(prompt.contains("Do not call any tools"));
            let response = if api_name == "chat-completions" {
                json!({
                    "choices": [{"message": {"content": "handoff"}}],
                    "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
                })
            } else {
                json!({
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "handoff"}]}],
                    "usage": {"input_tokens": 50, "output_tokens": 5}
                })
            };
            req.respond(tiny_http::Response::from_string(response.to_string()))
                .unwrap();
            let items = worker.join().unwrap().unwrap();
            assert!(
                items.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("handoff")
            );
        }
    }

    #[test]
    fn summarize_retries_without_tools_and_flattens_history_on_tool_calls() {
        for chat in [true, false] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let provider: Provider = serde_json::from_value(json!({
                "api": if chat { "chat-completions" } else { "responses" },
                "models": ["test"],
                "base_url": format!("http://{}/v1", server.server_addr()),
            }))
            .unwrap();
            let client = Llm::new(&provider, "test").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let body = if chat {
                json!({
                    "model": "test",
                    "tools": [{"type": "function", "function": {"name": "read", "parameters": {}}}],
                    "parallel_tool_calls": true,
                    "messages": [
                        {"role": "system", "content": "sys"},
                        {"role": "user", "content": "inspect files"},
                        {
                            "role": "assistant",
                            "content": "Checking files",
                            "reasoning_content": "internal thought",
                            "tool_calls": [
                                {"id": "c1", "type": "function", "function": {"name": "read", "arguments": r#"{"path":"a"}"#}},
                                {"id": "c2", "type": "function", "function": {"name": "pwd", "arguments": ""}}
                            ]
                        },
                        {"role": "tool", "tool_call_id": "c1", "content": "file body"},
                        {"role": "tool", "tool_call_id": "c2", "content": {"dir": "/tmp"}}
                    ]
                })
            } else {
                json!({
                    "model": "test",
                    "tools": [{"type": "function", "name": "read", "parameters": {}}],
                    "parallel_tool_calls": true,
                    "input": [
                        {"role": "user", "content": "inspect files"},
                        {"type": "reasoning", "id": "rs_1", "summary": []},
                        {"type": "function_call", "call_id": "c1", "name": "read", "arguments": r#"{"path":"a"}"#},
                        {"type": "function_call", "call_id": "c2", "name": "pwd", "arguments": ""},
                        {"type": "function_call_output", "call_id": "c1", "output": "file body"},
                        {"type": "function_call_output", "call_id": "c2", "output": {"dir": "/tmp"}}
                    ]
                })
            };
            let key = if chat { "messages" } else { "input" };
            let worker = std::thread::spawn(move || {
                let mut usages = Vec::new();
                let items = summarize(
                    &client,
                    &tools,
                    body,
                    1,
                    Tristate::Disabled,
                    vec!["inspect files".into()],
                    &mut |usage, _| {
                        usages.push(usage);
                        Ok(())
                    },
                    &mut |_, _, _| Ok(()),
                )?;
                Ok::<_, anyhow::Error>((items, usages))
            });

            // Attempt 1 sends tool_choice: "none" with tools and gets tool calls back.
            let mut req1 = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body1: Value = serde_json::from_reader(req1.as_reader()).unwrap();
            assert_eq!(body1["tool_choice"], "none");
            assert!(body1.get("tools").is_some());
            let resp1 = if chat {
                json!({
                    "choices": [{"message": {"tool_calls": [
                        {"id": "x1", "type": "function", "function": {"name": "read", "arguments": "{}"}}
                    ]}}],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
                })
            } else {
                json!({
                    "output": [{"type": "function_call", "call_id": "x1", "name": "read", "arguments": "{}"}],
                    "usage": {"input_tokens": 100, "output_tokens": 10}
                })
            };
            req1.respond(tiny_http::Response::from_string(resp1.to_string()))
                .unwrap();

            // Attempt 2 strips tools/tool_choice/parallel_tool_calls and flattens tool history.
            let mut req2 = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            let body2: Value = serde_json::from_reader(req2.as_reader()).unwrap();
            assert!(body2.get("tools").is_none());
            assert!(body2.get("tool_choice").is_none());
            assert!(body2.get("parallel_tool_calls").is_none());
            let items2 = body2[key].as_array().unwrap();
            assert!(
                items2.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("Tools are unavailable during compaction")
            );
            assert!(items2.iter().all(|item| {
                item.get("tool_calls").is_none()
                    && item.get("reasoning_content").is_none()
                    && item["role"] != "tool"
                    && item["type"] != "reasoning"
                    && item["type"] != "function_call"
                    && item["type"] != "function_call_output"
            }));
            if chat {
                assert_eq!(items2[0]["role"], "system");
                assert_eq!(items2[1]["content"], "inspect files");
                assert_eq!(items2[2]["role"], "assistant");
                assert_eq!(
                    items2[2]["content"],
                    "Checking files\n[Tool call: read] {\"path\":\"a\"}\n[Tool call: pwd]"
                );
                assert_eq!(items2[3]["role"], "user");
                assert_eq!(
                    items2[3]["content"],
                    "[Tool result: read]\nfile body\n\n[Tool result: pwd]\n{\"dir\":\"/tmp\"}"
                );
            } else {
                assert_eq!(items2[0]["content"], "inspect files");
                assert_eq!(items2[1]["role"], "assistant");
                assert_eq!(
                    items2[1]["content"],
                    "[Tool call: read] {\"path\":\"a\"}\n[Tool call: pwd]"
                );
                assert_eq!(items2[2]["role"], "user");
                assert_eq!(
                    items2[2]["content"],
                    "[Tool result: read]\nfile body\n\n[Tool result: pwd]\n{\"dir\":\"/tmp\"}"
                );
            }
            let resp2 = if chat {
                json!({
                    "choices": [{"message": {"content": "clean summary"}}],
                    "usage": {"prompt_tokens": 80, "completion_tokens": 12, "total_tokens": 92}
                })
            } else {
                json!({
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "clean summary"}]}],
                    "usage": {"input_tokens": 80, "output_tokens": 12}
                })
            };
            req2.respond(tiny_http::Response::from_string(resp2.to_string()))
                .unwrap();

            let (items, usages) = worker.join().unwrap().unwrap();
            assert!(
                items.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("clean summary")
            );
            assert_eq!(
                usages,
                [
                    Usage {
                        input: Some(100),
                        output: Some(10),
                        total: Some(110),
                        cached: None,
                    },
                    Usage {
                        input: Some(80),
                        output: Some(12),
                        total: Some(92),
                        cached: None,
                    },
                ]
            );
        }
    }

    #[test]
    fn summarize_fails_if_tool_free_retry_still_returns_tool_calls() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", server.server_addr()),
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let body = json!({
            "model": "test",
            "tools": [{"type": "function", "function": {"name": "read", "parameters": {}}}],
            "messages": [{"role": "user", "content": "task"}],
        });
        let worker = std::thread::spawn(move || {
            let mut usages = Vec::new();
            let err = summarize(
                &client,
                &tools,
                body,
                0,
                Tristate::Disabled,
                vec!["task".into()],
                &mut |usage, _| {
                    usages.push(usage);
                    Ok(())
                },
                &mut |_, _, _| Ok(()),
            )
            .unwrap_err();
            (err, usages)
        });
        for (input, output, total) in [(100, 10, 110), (80, 5, 85)] {
            let req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            req.respond(tiny_http::Response::from_string(
                json!({
                    "choices": [{"message": {"tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}
                    ]}}],
                    "usage": {"prompt_tokens": input, "completion_tokens": output, "total_tokens": total}
                })
                .to_string(),
            ))
            .unwrap();
        }
        let (err, usages) = worker.join().unwrap();
        assert_eq!(
            err.to_string(),
            "The compaction request returned tool calls"
        );
        assert_eq!(
            usages,
            [
                Usage {
                    input: Some(100),
                    output: Some(10),
                    total: Some(110),
                    cached: None,
                },
                Usage {
                    input: Some(80),
                    output: Some(5),
                    total: Some(85),
                    cached: None,
                },
            ]
        );
    }

    #[test]
    fn summarize_retries_when_provider_rejects_tool_choice_none() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "api": "chat-completions",
            "models": ["test"],
            "base_url": format!("http://{}/v1", server.server_addr()),
        }))
        .unwrap();
        let client = Llm::new(&provider, "test").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let body = json!({
            "model": "test",
            "tools": [{"type": "function", "function": {"name": "read", "parameters": {}}}],
            "messages": [{"role": "user", "content": "task"}],
        });
        let worker = std::thread::spawn(move || {
            summarize(
                &client,
                &tools,
                body,
                0,
                Tristate::Disabled,
                vec!["task".into()],
                &mut |_, _| Ok(()),
                &mut |_, _, _| Ok(()),
            )
        });
        let mut req1 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body1: Value = serde_json::from_reader(req1.as_reader()).unwrap();
        assert_eq!(body1["tool_choice"], "none");
        req1.respond(
            tiny_http::Response::from_string(
                json!({"error": {"param": "tool_choice", "message": "Unsupported parameter"}})
                    .to_string(),
            )
            .with_status_code(400),
        )
        .unwrap();

        let mut req2 = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let body2: Value = serde_json::from_reader(req2.as_reader()).unwrap();
        assert!(body2.get("tool_choice").is_none());
        assert!(body2.get("tools").is_some());
        req2.respond(tiny_http::Response::from_string(
            json!({
                "choices": [{"message": {"content": "fallback summary"}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
            })
            .to_string(),
        ))
        .unwrap();

        let items = worker.join().unwrap().unwrap();
        assert!(
            items.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("fallback summary")
        );
    }
}
