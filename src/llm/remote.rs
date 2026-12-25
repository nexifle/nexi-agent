//! Responses v2 compaction uses a request-only control on the usual endpoint.
use super::*;

const RETAINED_TOKENS: usize = 20_000;

pub(super) fn summarize(
    client: &Llm,
    tools: &Tools,
    mut body: Value,
    prefix: usize,
    max_retries: u32,
    progress: &mut dyn FnMut(Progress) -> Result<()>,
    live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
) -> Result<(Vec<Value>, Reply)> {
    ensure!(
        client.api == Api::Responses,
        "Remote compaction requires Responses"
    );
    let input = body["input"]
        .as_array_mut()
        .context("Expected Responses input")?;
    ensure!(prefix <= input.len(), "Invalid compaction prefix");
    input.push(json!({"type":"compaction_trigger"}));
    let mut retries = 0;
    let (checkpoint, mut reply) = loop {
        ensure!(!tools.cancelled(), "Stopped by user");
        if let Some(member) = &tools.member {
            member.check()?;
        }
        match summarize_once(client, &body, &tools.cancel, live) {
            Ok(done) => break done,
            Err(error) => {
                ensure!(!tools.cancelled(), "Stopped by user");
                let Some(delay) = retry::delay(&error, retries).filter(|_| retries < max_retries)
                else {
                    return Err(error);
                };
                retries += 1;
                progress(Progress::Retrying(format!(
                    "Retry {retries}/{max_retries} · {}s delay · {error}",
                    delay.as_secs()
                )))?;
                let start = std::time::Instant::now();
                while let Some(left) = delay.checked_sub(start.elapsed()) {
                    ensure!(!tools.cancelled(), "Stopped by user");
                    std::thread::sleep(left.min(Duration::from_millis(25)));
                }
            }
        }
    };
    reply.effort = reply.effort.or_else(|| client.effort.clone());
    let input = body["input"].as_array_mut().unwrap();
    input.pop(); // The trigger never enters durable history.
    let mut history = retain(input.drain(prefix..), RETAINED_TOKENS);
    history.push(checkpoint);
    Ok((history, reply))
}

fn summarize_once(
    client: &Llm,
    body: &Value,
    cancel: &std::sync::atomic::AtomicBool,
    live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
) -> Result<(Value, Reply)> {
    let session = http::Session::new(&client.runtime, cancel);
    let response = session.wait(client.post(body))??;
    let status = response.status();
    if !status.is_success() {
        let after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let raw = session.wait(response.text())?.unwrap_or_default();
        let error = serde_json::from_str::<Value>(&raw).unwrap_or_default();
        let message = http_error_message(&raw, &error, "Remote compaction failed");
        if retry::status(status.as_u16()) {
            return Err(retry::failure(
                format!("HTTP {status}: {message}"),
                after.as_deref(),
            ));
        }
        bail!("HTTP {status}: {message}");
    }
    let result = collect(BufReader::new(session.reader(response)), live);
    session.check()?;
    result
}

// Unlike a normal turn, a successful compaction needs no text. Never execute
// tool calls or install assistant messages emitted alongside the checkpoint.
fn collect(
    mut reader: impl BufRead,
    live: &mut dyn FnMut(&str, Usage, u64) -> Result<()>,
) -> Result<(Value, Reply)> {
    while reader
        .fill_buf()?
        .first()
        .is_some_and(u8::is_ascii_whitespace)
    {
        reader.consume(1);
    }
    let mut checkpoint = None;
    let (response, usage) = if reader.fill_buf()?.first() == Some(&b'{') {
        let response: Value = serde_json::from_reader(reader)?;
        let usage = Usage::parse(&response["usage"]);
        if usage != Usage::default() {
            live("", usage, 0)?;
        }
        (response, usage)
    } else {
        let mut data = String::new();
        let mut event = String::new();
        let mut completed = None;
        let mut accumulated_usage = Usage::default();
        for line in reader.lines().chain(std::iter::once(Ok(String::new()))) {
            let line = line?;
            if let Some(value) = line.strip_prefix("data:") {
                data.push_str(value.trim_start());
                data.push('\n');
            } else if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_owned();
            } else if line.is_empty() && !data.is_empty() {
                if data.trim() == "[DONE]" {
                    break;
                }
                let mut chunk: Value = serde_json::from_str(&data)?;
                let usage = Usage::parse(
                    chunk["response"]
                        .get("usage")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&chunk["usage"]),
                );
                if usage != Usage::default() {
                    let previous_usage = accumulated_usage;
                    accumulated_usage.merge(usage);
                    if accumulated_usage != previous_usage {
                        live("", accumulated_usage, 0)?;
                    }
                }
                match chunk["type"].as_str().unwrap_or(&event) {
                    "response.output_item.done" if chunk["item"]["type"] == "compaction" => {
                        ensure!(checkpoint.is_none(), "Expected exactly one compaction item");
                        checkpoint = Some(chunk["item"].take());
                    }
                    "response.completed" => {
                        completed = Some(chunk["response"].take());
                        break;
                    }
                    "response.failed" | "response.incomplete" | "error" => {
                        let reason = [
                            &chunk["response"]["error"]["message"],
                            &chunk["response"]["incomplete_details"]["reason"],
                            &chunk["error"]["message"],
                            &chunk["message"],
                        ]
                        .into_iter()
                        .find_map(Value::as_str)
                        .unwrap_or("Incomplete response");
                        if retry::stream_error(&chunk, reason) {
                            return Err(retry::failure(
                                format!("Remote compaction failed: {reason}"),
                                None,
                            ));
                        }
                        bail!("Remote compaction failed: {reason}");
                    }
                    _ => {}
                }
                data.clear();
                event.clear();
            }
        }
        let completed = match completed {
            Some(response) => response,
            None => {
                return Err(retry::failure(
                    "Compaction stream ended before response.completed".into(),
                    None,
                ));
            }
        };
        (completed, accumulated_usage)
    };
    if !response["error"].is_null() && retry::provider_error(&response["error"]) {
        return Err(retry::failure(
            response["error"]["message"]
                .as_str()
                .unwrap_or("Remote compaction failed")
                .to_owned(),
            None,
        ));
    }
    if let Some(message) = response["error"]["message"].as_str() {
        bail!("{message}");
    }
    ensure!(
        response.is_object()
            && response["error"].is_null()
            && response
                .get("status")
                .is_none_or(|status| status == "completed"),
        "Incomplete compaction response"
    );
    // Some servers send only the final output array; others also repeat the
    // output_item.done snapshot there. Count each checkpoint just once.
    let mut checkpoints = response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "compaction");
    if let Some(item) = checkpoints.next() {
        ensure!(
            checkpoints.next().is_none(),
            "Expected exactly one compaction item"
        );
        if let Some(done) = checkpoint.as_ref() {
            ensure!(
                done["encrypted_content"] == item["encrypted_content"],
                "Conflicting compaction items"
            );
        }
        checkpoint = Some(item.clone());
    }
    let checkpoint = checkpoint.context("Expected exactly one compaction item")?;
    ensure!(
        checkpoint["encrypted_content"]
            .as_str()
            .is_some_and(|content| !content.trim().is_empty()),
        "Missing encrypted compaction content"
    );
    Ok((
        checkpoint,
        Reply {
            text: String::new(),
            estimate: Default::default(),
            usage,
            effort: response["reasoning"]["effort"].as_str().map(str::to_owned),
        },
    ))
}

// Harness-injected `role: "user"` blocks that should not be carried over
// across remote compactions. Tagged blocks require both opening and closing
// lines so ordinary user text mentioning a tag stays intact. Mid-session
// `<workspace_instructions updated="true">` updates stay retained because
// `input[0]` keeps the frozen initial copy.
fn is_non_user_carryover(item: &Value) -> bool {
    let Some(content) = item["content"].as_str() else {
        return false;
    };
    if item["type"] == "message"
        && content.starts_with(&format!("<{} name=\"", super::tools::SKILL_TAG))
    {
        return true;
    }
    let mail = super::tools::MAIL_TAG;
    if content.starts_with(&format!("<{mail}>\n")) && content.ends_with(&format!("\n</{mail}>")) {
        return true;
    }
    if content.starts_with("<skill_catalog_update>\n")
        && content.ends_with("\n</skill_catalog_update>")
    {
        return true;
    }
    if content.starts_with("<turn_handoff>\n") && content.ends_with("\n</turn_handoff>") {
        return true;
    }
    let state = super::tools::STATE_TAG;
    if content.starts_with(&format!("<{state} ")) && content.ends_with(&format!("\n</{state}>")) {
        return true;
    }
    if content
        .strip_prefix(local::SUMMARY_PREFIX)
        .is_some_and(|tail| tail.starts_with('\n'))
    {
        return true;
    }
    content == EMPTY_REPLY_NUDGE
}

// Spend the carryover budget newest first, then restore chronological order.
fn retain(input: impl DoubleEndedIterator<Item = Value>, mut remaining: usize) -> Vec<Value> {
    let mut items = Vec::new();
    for mut item in input.rev() {
        if remaining == 0 {
            break;
        }
        if item["role"] != "user" || is_non_user_carryover(&item) {
            continue;
        }
        let before = remaining;
        match &mut item["content"] {
            Value::String(text) => trim_text(text, &mut remaining),
            Value::Array(parts) => {
                parts.retain_mut(|part| {
                    if remaining == 0 || part["type"] == "input_image" {
                        return false;
                    }
                    let Some(Value::String(text)) = part.get_mut("text") else {
                        return false;
                    };
                    if text.is_empty() {
                        return false;
                    }
                    trim_text(text, &mut remaining);
                    !text.is_empty()
                });
                if parts.is_empty() {
                    continue;
                }
                if parts.len() == 1
                    && parts[0]["type"] == "input_text"
                    && let Some(text) = parts[0]["text"].as_str()
                {
                    item["content"] = Value::String(text.to_owned());
                }
            }
            _ => continue,
        }
        remaining = remaining.min(before - 1);
        items.push(item);
    }
    items.reverse();
    items
}

fn trim_text(text: &mut String, remaining: &mut usize) {
    let tokens = tokens::text_tokens(text) as usize;
    if tokens > *remaining {
        let half = *remaining * 2;
        let head = text.floor_char_boundary(half);
        let tail = text.ceil_char_boundary(text.len() - half);
        text.replace_range(
            head..tail,
            &format!("…{} tokens truncated…", tokens - *remaining),
        );
    }
    *remaining = remaining.saturating_sub(tokens);
}

fn truncate_fallback_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const MARKER: &str = "\n…[truncated]…\n";
    if max_bytes <= MARKER.len() + 2 {
        return text[..text.floor_char_boundary(max_bytes)].to_owned();
    }
    let keep = max_bytes - MARKER.len();
    let head = text.floor_char_boundary(keep / 2);
    let tail = text.ceil_char_boundary(text.len() - (keep - keep / 2));
    if head >= tail {
        return text.to_owned();
    }
    format!("{}{MARKER}{}", &text[..head], &text[tail..])
}

pub(super) fn build_fallback(snapshot: &Value, prefix: usize) -> Vec<Value> {
    let Some(input) = snapshot["input"].as_array() else {
        return Vec::new();
    };
    let slice = input.get(prefix..).unwrap_or(&[]);
    let state = super::tools::STATE_TAG;
    let state_open = format!("<{state} ");
    let state_close = format!("\n</{state}>");
    let mut sections = Vec::new();
    for item in slice {
        if item["type"] == "reasoning" || item["type"] == "compaction" {
            continue;
        }
        if item["type"] == "function_call" {
            let name = item["name"].as_str().unwrap_or("tool");
            let args = item["arguments"].as_str().unwrap_or("");
            sections.push(format!(
                "Tool call {name}: {}",
                truncate_fallback_text(args, 1_024)
            ));
            continue;
        }
        if item["type"] == "function_call_output" {
            let output = match &item["output"] {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            sections.push(format!(
                "Tool result:\n{}",
                truncate_fallback_text(&output, 4_000)
            ));
            continue;
        }
        let role = item["role"].as_str().unwrap_or_default();
        let text = match &item["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| {
                    matches!(
                        part["type"].as_str(),
                        Some("text" | "input_text" | "output_text")
                    )
                    .then(|| part["text"].as_str())
                    .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == EMPTY_REPLY_NUDGE {
            continue;
        }
        if trimmed.starts_with(&state_open) && trimmed.ends_with(&state_close) {
            continue;
        }
        if role == "assistant" || (item["type"] == "message" && role.is_empty()) {
            sections.push(format!(
                "Assistant:\n{}",
                truncate_fallback_text(trimmed, 4_000)
            ));
        } else if role == "user" {
            sections.push(format!("User:\n{}", truncate_fallback_text(trimmed, 4_000)));
        }
    }
    if sections.is_empty() {
        return Vec::new();
    }
    vec![json!({
        "role": "user",
        "content": format!("{}\n{}", local::SUMMARY_PREFIX, sections.join("\n\n")),
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(base: &str) -> Llm {
        let provider: Provider = serde_json::from_value(json!({
            "api":"responses", "models":["test"], "base_url":base
        }))
        .unwrap();
        Llm::new(&provider, "test").unwrap()
    }

    #[test]
    fn refuses_duplicate_or_unfinished_checkpoints() {
        let item = json!({"type":"compaction","encrypted_content":"checkpoint"});
        let repeated = json!({"output":[item, item]}).to_string();
        let mut live = |_: &str, _: Usage, _: u64| Ok(());
        assert!(collect(repeated.as_bytes(), &mut live).is_err());
        let stream =
            format!("data: {{\"type\":\"response.output_item.done\",\"item\":{item}}}\n\n");
        assert!(collect(stream.as_bytes(), &mut live).is_err());
        let json = json!({"output":[item]}).to_string();
        assert_eq!(collect(json.as_bytes(), &mut live).unwrap().0, item);
    }

    #[test]
    fn reports_usage_before_rejecting_a_json_checkpoint() {
        let response = json!({
            "output": [{"type": "compaction", "encrypted_content": ""}],
            "usage": {"input_tokens": 100, "output_tokens": 23}
        })
        .to_string();
        let mut updates = Vec::new();
        let result = collect(response.as_bytes(), &mut |_, usage, _| {
            updates.push(usage);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(
            updates,
            [Usage {
                input: Some(100),
                output: Some(23),
                total: Some(123),
                cached: None,
            }]
        );
    }

    #[test]
    fn merges_usage_snapshots_when_completion_omits_usage() {
        let stream = concat!(
            "data: {\"type\":\"response.in_progress\",\"response\":{\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":50}}}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"checkpoint\"},\"usage\":{\"output_tokens\":23}}\n\n",
            "data: {\"usage\":{\"output_tokens\":23}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
        );
        let mut updates = Vec::new();
        let (_, reply) = collect(stream.as_bytes(), &mut |_, usage, _| {
            updates.push(usage);
            Ok(())
        })
        .unwrap();

        let input_usage = Usage {
            input: Some(100),
            cached: Some(50),
            ..Default::default()
        };
        let complete_usage = Usage {
            output: Some(23),
            total: Some(123),
            ..input_usage
        };
        assert_eq!(updates, [input_usage, complete_usage]);
        assert_eq!(reply.usage, complete_usage);
    }

    #[test]
    fn retains_newest_text_first() {
        let user = |text: &str| json!({"role":"user","content":text});
        let history = [user("old"), user("middlexxxx"), user("new")];
        assert_eq!(
            retain(history.into_iter(), 3),
            vec![user("midd…1 tokens truncated…xxxx"), user("new")]
        );
    }

    #[test]
    fn skips_slash_skill_messages_without_dropping_user_text() {
        let user = |text: &str| json!({"role":"user","content":text});
        let skill = |name: &str| {
            json!({
                "type":"message",
                "role":"user",
                "content":format!("<skill name=\"{name}\">\nbody\n</skill>")
            })
        };
        // A skill body is never retained, even when it is the newest item and
        // the budget could keep every ordinary user message.
        let history = [user("first"), skill("alpha"), user("middle"), skill("beta")];
        assert_eq!(
            retain(history.into_iter(), 1024),
            vec![user("first"), user("middle")]
        );
        // Ordinary user text that merely contains a skill tag, or an explicit
        // input message without the tag, stays intact.
        let literal = user("<skill name=\"alpha\">\nuser text\n</skill>");
        let explicit = json!({"type":"message","role":"user","content":"ordinary text"});
        assert_eq!(
            retain([literal.clone(), explicit.clone()].into_iter(), 1024),
            vec![literal, explicit]
        );
    }

    #[test]
    fn drops_harness_blocks_local_summaries_nudges_and_images_while_keeping_user_text_and_guide_updates()
     {
        let user = |text: &str| json!({"role":"user","content":text});
        let guide_update =
            "<workspace_instructions updated=\"true\">\nNew rule\n</workspace_instructions>";
        let inline_mention = "Why did <team_updates> appear in the transcript?";
        let inline_handoff = "What does <turn_handoff> mean in logs?";
        let history = [
            user("first real prompt"),
            user("<team_updates>\nFrom supervisor/worker · done\n</team_updates>"),
            user(
                "<skill_catalog_update>\n{\"added\":[\"a\"],\"removed\":[]}\n</skill_catalog_update>",
            ),
            user("<turn_handoff>\nTool result:\nprior output\n</turn_handoff>"),
            user(
                "<workspace_state kind=\"checkpoint\" through=\"event:5\">\n[]\n</workspace_state>",
            ),
            user(&format!("{}\nold local summary", local::SUMMARY_PREFIX)),
            user(EMPTY_REPLY_NUDGE),
            // Tool read screenshot wrapper (image-only array).
            json!({"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,abc"}]}),
            // Multimodal user prompt: drop image, keep unwrapped text.
            json!({"role":"user","content":[
                {"type":"input_text","text":"why is this broken?"},
                {"type":"input_image","image_url":"data:image/png;base64,def"}
            ]}),
            // Mid-session AGENTS.md update and ordinary text mentioning a tag stay kept.
            user(guide_update),
            user(inline_mention),
            user(inline_handoff),
        ];
        assert_eq!(
            retain(history.into_iter(), RETAINED_TOKENS),
            vec![
                user("first real prompt"),
                user("why is this broken?"),
                user(guide_update),
                user(inline_mention),
                user(inline_handoff),
            ]
        );
    }

    #[test]
    fn sends_full_projection_but_installs_only_users_and_one_checkpoint() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let client = client(&format!("http://{}/v1", server.server_addr()));
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let body = json!({"model":"test","stream":true,"store":false,"tools":[{"type":"function","name":"read"}],"input":[
            {"role":"user","content":"prefix"}, {"role":"user","content":"first"},
            {"type":"compaction","encrypted_content":"old"}, {"role":"assistant","content":"answer"},
            {"type":"function_call","name":"read"}, {"role":"user","content":"last"}
        ]});
        let mut expected = body.clone();
        expected["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"compaction_trigger"}));
        let worker = std::thread::spawn(move || {
            let mut request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(request.url(), "/v1/responses");
            let actual: Value = serde_json::from_reader(request.as_reader()).unwrap();
            assert_eq!(actual, expected);
            request.respond(tiny_http::Response::from_string(concat!(
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}\n\n",
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"new\"},\"usage\":{\"input_tokens\":100,\"output_tokens\":5}}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"total_tokens\":123}}}\n\n"
            ))).unwrap();
        });
        let mut live = Vec::new();
        let (items, reply) = summarize(
            &client,
            &tools,
            body,
            1,
            client.max_retries,
            &mut |_| Ok(()),
            &mut |text, usage, output| {
                live.push((text.to_owned(), usage, output));
                Ok(())
            },
        )
        .unwrap();
        worker.join().unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(live[0].0, "");
        assert_eq!(live[0].1.output, Some(5));
        assert_eq!(live[1].1.output, Some(23));
        assert_eq!(
            items,
            vec![
                json!({"role":"user","content":"first"}),
                json!({"role":"user","content":"last"}),
                json!({"type":"compaction","encrypted_content":"new"})
            ]
        );
        assert_eq!(reply.usage.total, Some(123));
        assert_eq!(reply.usage.output, Some(23));
        assert!(reply.text.is_empty());
    }

    #[test]
    fn retries_transient_failures_without_duplicating_compaction_trigger() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let client = client(&format!("http://{}/v1", server.server_addr()));
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let body = json!({
            "model":"test",
            "stream":true,
            "store":false,
            "input":[{"role":"user","content":"prefix"},{"role":"user","content":"last"}]
        });
        let worker = std::thread::spawn(move || {
            let mut events = Vec::new();
            let result = summarize(
                &client,
                &tools,
                body,
                1,
                3,
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
                &mut |_, _, _| Ok(()),
            );
            (result, events)
        });
        let responses = [
            (502, "<html>Bad Gateway</html>"),
            (
                503,
                r#"{"error":{"message":"Service temporarily unavailable"}}"#,
            ),
            (
                200,
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"partial\"}}\n\n",
            ),
            (
                200,
                concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"final\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"total_tokens\":42}}}\n\n"
                ),
            ),
        ];
        for (status, payload) in responses {
            let mut request = server
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            let actual: Value = serde_json::from_reader(request.as_reader()).unwrap();
            let triggers = actual["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "compaction_trigger")
                .count();
            assert_eq!(triggers, 1, "expected exactly one trigger per attempt");
            request
                .respond(tiny_http::Response::from_string(payload).with_status_code(status))
                .unwrap();
        }
        let (result, events) = worker.join().unwrap();
        let (items, reply) = result.unwrap();
        assert_eq!(reply.usage.total, Some(42));
        assert_eq!(
            items.last().unwrap(),
            &json!({"type":"compaction","encrypted_content":"final"})
        );
        assert_eq!(events.len(), 3);
        assert!(matches!(&events[0], Progress::Retrying(msg) if msg.starts_with("Retry 1/3")));
        assert!(matches!(&events[1], Progress::Retrying(msg) if msg.starts_with("Retry 2/3")));
        assert!(matches!(&events[2], Progress::Retrying(msg) if msg.starts_with("Retry 3/3")));
    }

    #[test]
    fn skips_retry_for_permanent_errors_unsupported_checkpoints_and_zero_budget() {
        let cases = [
            (
                3,
                400,
                r#"{"error":{"message":"invalid compaction request"}}"#,
                "HTTP 400 Bad Request: invalid compaction request",
            ),
            (
                3,
                404,
                r#"{"error":{"message":"not found"}}"#,
                "HTTP 404 Not Found: not found",
            ),
            (
                3,
                200,
                r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"no checkpoint"}]}]}"#,
                "Expected exactly one compaction item",
            ),
            (
                0,
                503,
                r#"{"error":{"message":"temporarily unavailable"}}"#,
                "HTTP 503 Service Unavailable: temporarily unavailable",
            ),
        ];
        for (limit, status, payload, expected_err) in cases {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let client = client(&format!("http://{}/v1", server.server_addr()));
            let dir = tempfile::tempdir().unwrap();
            let tools = Tools::new(dir.path()).unwrap();
            let body = json!({"model":"test","input":[{"role":"user","content":"hi"}]});
            let worker = std::thread::spawn(move || {
                summarize(
                    &client,
                    &tools,
                    body,
                    0,
                    limit,
                    &mut |_| Ok(()),
                    &mut |_, _, _| Ok(()),
                )
            });
            let req = server
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
            req.respond(tiny_http::Response::from_string(payload).with_status_code(status))
                .unwrap();
            assert!(
                server.recv_timeout(Duration::from_millis(100)).is_err()
                    || server
                        .recv_timeout(Duration::from_millis(10))
                        .ok()
                        .flatten()
                        .is_none(),
                "unexpected retry for status {status} / limit {limit}"
            );
            let error = worker.join().unwrap().err().unwrap().to_string();
            assert!(error.contains(expected_err), "{error}");
        }
    }

    #[test]
    fn cancellation_during_retry_backoff_stops_promptly() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let client = client(&format!("http://{}/v1", server.server_addr()));
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools::new(dir.path()).unwrap();
        let cancel = tools.cancel.clone();
        let body = json!({"model":"test","input":[{"role":"user","content":"hi"}]});
        let worker = std::thread::spawn(move || {
            summarize(
                &client,
                &tools,
                body,
                0,
                3,
                &mut |event| {
                    if matches!(event, Progress::Retrying(_)) {
                        cancel.store(true, std::sync::atomic::Ordering::Release);
                    }
                    Ok(())
                },
                &mut |_, _, _| Ok(()),
            )
        });
        let req = server
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        req.respond(
            tiny_http::Response::from_string(r#"{"error":{"message":"busy"}}"#)
                .with_status_code(503),
        )
        .unwrap();
        let error = worker.join().unwrap().err().unwrap().to_string();
        assert_eq!(error, "Stopped by user");
    }
}
