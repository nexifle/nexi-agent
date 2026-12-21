//! Local compaction uses a normal model request without publishing its output.
use super::*;

const SUMMARIZATION_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.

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
    let prefix_tokens = super::context::cost(&prefix_only).div_ceil(4);
    // Keep the same tool schemas as the original prefix (they may contain
    // instructions). Never execute calls from a checkpoint request.
    body[key]
        .as_array_mut()
        .context("Expected a message list")?
        .push(api.user_message(SUMMARIZATION_PROMPT, &[]));
    let limit = client.max_retries;
    let mut retries = 0;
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
                ensure!(
                    !calls.pending(),
                    "The compaction request returned tool calls"
                );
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
    let summary_tokens = (reply.text.len() + SUMMARY_PREFIX.len() + 64).div_ceil(4) as u64;
    let remaining_room = input_limit
        .saturating_sub(prefix_tokens)
        .saturating_sub(summary_tokens);
    let max_user_tokens = (remaining_room / 2).min(USER_MESSAGE_MAX_TOKENS as u64) as usize;
    Ok(replacement(api, users, &reply.text, max_user_tokens))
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
        let total_tokens: u64 = items
            .iter()
            .map(|item| super::context::cost(item).div_ceil(4))
            .sum();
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
}
