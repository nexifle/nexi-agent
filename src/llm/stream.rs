//! Read server-sent events independently of HTTP chunk and UTF-8 boundaries.
use super::{Api, Calls, Reply, Usage};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::io::BufRead;

#[cfg(test)]
fn read(
    reader: impl BufRead,
    api: Api,
    emit: impl FnMut(&str, Usage) -> Result<()>,
) -> Result<Reply> {
    read_with_calls(reader, api, &mut Calls::default(), emit)
}

pub(super) fn read_with_calls(
    reader: impl BufRead,
    api: Api,
    calls: &mut Calls,
    mut emit: impl FnMut(&str, Usage) -> Result<()>,
) -> Result<Reply> {
    let mut reply = Reply {
        estimate: Default::default(),
        text: String::new(),
        usage: Usage::default(),
        effort: None,
    };
    let mut data = String::new();
    let mut event = String::new();
    let mut finished = false;
    for line in reader.lines().chain(std::iter::once(Ok(String::new()))) {
        let line = line.context("Failed to read response stream")?;
        let line = line.trim_start_matches('\u{feff}');
        if !line.is_empty() {
            if let Some(value) = line.strip_prefix("data:") {
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
                data.push('\n');
            } else if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_owned();
            }
            continue;
        }
        if data.trim().is_empty() {
            event.clear();
            data.clear();
            continue;
        }
        if data.trim() == "[DONE]" {
            finished = true;
            break;
        }
        let chunk: Value =
            serde_json::from_str(&data).context("Invalid JSON in response stream")?;
        data.clear();
        let kind = chunk["type"].as_str().unwrap_or(&event);
        if !chunk["error"].is_null()
            || matches!(kind, "error" | "response.failed" | "response.incomplete")
        {
            let reason = [
                &chunk["error"]["message"],
                &chunk["error"],
                &chunk["message"],
                &chunk["response"]["error"]["message"],
                &chunk["response"]["incomplete_details"]["reason"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("Incomplete response");
            if super::retry::provider_error(&chunk["error"])
                || super::retry::provider_error(&chunk["response"]["error"])
                || super::retry::provider_error(&chunk)
            {
                return Err(super::retry::failure(
                    format!("Provider stream failed: {reason}"),
                    None,
                ));
            }
            bail!("Provider stream failed: {reason}");
        }
        let usage = Usage::parse(
            chunk["response"]
                .get("usage")
                .filter(|v| !v.is_null())
                .unwrap_or(&chunk["usage"]),
        );
        let delta = match api {
            Api::ChatCompletions => {
                let choice = &chunk["choices"][0];
                if let Some(reason) = choice["finish_reason"].as_str() {
                    ensure!(
                        reason != "length",
                        "The response reached the token limit and was truncated"
                    );
                    finished = true;
                }
                let part = &choice["delta"];
                calls.chat_delta(part);
                part["content"]
                    .as_str()
                    .or_else(|| part["refusal"].as_str())
            }
            Api::Responses => match kind {
                "response.output_text.delta" | "response.refusal.delta" => chunk["delta"].as_str(),
                "response.output_item.done" => {
                    // Some compatible endpoints omit the final output array.
                    calls.finished_item(&chunk["item"]);
                    None
                }
                "response.completed" => {
                    let response = &chunk["response"];
                    if response["output"].is_array() {
                        calls.collect(api, response);
                        reply.text = api.reply_text(response, calls.pending())?;
                    }
                    reply.usage.merge(usage);
                    reply.effort = response["reasoning"]["effort"].as_str().map(str::to_owned);
                    finished = true;
                    break;
                }
                _ => None,
            },
        };
        let text = delta.unwrap_or_default();
        if !text.is_empty() || usage != Usage::default() {
            // A previous output snapshot no longer covers newly arrived text.
            if !text.is_empty() {
                reply.usage.output = None;
                reply.usage.total = None;
            }
            reply.usage.merge(usage);
            reply.text.push_str(text);
            emit(text, reply.usage)?;
        }
        event.clear();
    }
    if !finished {
        return Err(super::retry::failure(
            "Response stream ended before completion".into(),
            None,
        ));
    }
    ensure!(
        calls.pending() || !reply.text.trim().is_empty(),
        "The provider returned no text"
    );
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn chat_handles_fragmented_utf8_crlf_comments_and_usage_after_finish() {
        let sse = concat!(
            ": heartbeat\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\r\n\r\n",
            "data:{\"choices\":[{\"delta\":{\"content\":\"Hi 🌍\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"!\"},\n",
            "data: \"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parts = Vec::new();
        let reply = read(
            BufReader::with_capacity(1, sse.as_bytes()),
            Api::ChatCompletions,
            |part, _| {
                if !part.is_empty() {
                    parts.push(part.to_owned());
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(parts, ["Hi 🌍", "!"]);
        assert_eq!(reply.text, "Hi 🌍!");
        assert_eq!(reply.usage.total, Some(6));
    }

    #[test]
    fn responses_skips_reasoning_and_does_not_repeat_completed_text() {
        let sse = r#"event: response.reasoning_summary_text.delta
data: {"delta":"ignored"}

event: response.output_text.delta
data: {"delta":"hello"}

data: {"type":"response.output_text.delta","delta":" world"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hello world"}]}],"usage":{"total_tokens":19},"reasoning":{"effort":"low"}}}

"#;
        let mut text = String::new();
        let reply = read(sse.as_bytes(), Api::Responses, |part, _| {
            text.push_str(part);
            Ok(())
        })
        .unwrap();
        assert_eq!(text, "hello world");
        assert_eq!(reply.text, text);
        assert_eq!(reply.usage.total, Some(19));
        assert_eq!(reply.effort.as_deref(), Some("low"));
    }

    #[test]
    fn usage_snapshots_arrive_before_completion_and_merge_without_double_counting() {
        for (api, sse) in [
            (
                Api::ChatCompletions,
                r#"data: {"usage":{"prompt_tokens":31}}

data: {"choices":[{"delta":{"content":"Hi"}}],"usage":{"completion_tokens":1}}

data: {"choices":[{"delta":{"content":"!"}}]}

data: {"usage":{"completion_tokens":2}}

data: [DONE]

"#,
            ),
            (
                Api::Responses,
                r#"data: {"type":"response.created","response":{"usage":{"input_tokens":31}}}

data: {"type":"response.output_text.delta","delta":"Hi","usage":{"output_tokens":1}}

data: {"type":"response.output_text.delta","delta":"!"}

data: {"type":"response.completed","response":{"usage":{"output_tokens":2}}}

"#,
            ),
        ] {
            let mut events = Vec::new();
            let reply = read(sse.as_bytes(), api, |text, usage| {
                events.push((text.to_owned(), usage));
                Ok(())
            })
            .unwrap();
            assert!(events[0].0.is_empty());
            assert_eq!(events[0].1.input, Some(31));
            assert_eq!(events[1].1.total, Some(32));
            assert_eq!(events[2].1.output, None);
            assert_eq!(events[2].1.total, None);
            assert_eq!(reply.text, "Hi!");
            assert_eq!(reply.usage.total, Some(33));
        }
    }

    #[test]
    fn rejects_truncated_malformed_and_failed_streams() {
        for (api, data, reason) in [
            (
                Api::ChatCompletions,
                r#"{"choices":[{"delta":{"content":"partial"}}]}"#,
                "before completion",
            ),
            (
                Api::ChatCompletions,
                r#"{"choices":[{"finish_reason":"length"}]}"#,
                "token limit",
            ),
            (
                Api::ChatCompletions,
                r#"{"error":{"message":"failure"}}"#,
                "failure",
            ),
            (
                Api::Responses,
                r#"{"type":"response.failed","response":{"error":{"message":"failed"}}}"#,
                "failed",
            ),
            (
                Api::Responses,
                r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
                "max_output_tokens",
            ),
            (Api::Responses, "invalid", "Invalid JSON"),
        ] {
            let stream = format!("data: {data}\n\n");
            let error = read(stream.as_bytes(), api, |_, _| Ok(())).err().unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}
