//! Read server-sent events independently of HTTP chunk and UTF-8 boundaries.
use super::{Api, Calls, Progress, Reply, StreamingCall, Usage};
use crate::usage::StreamingEstimator;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::io::BufRead;
use std::time::{Duration, Instant};

const CALL_THROTTLE: Duration = Duration::from_millis(100);
const CALL_BYTE_STEP: usize = 1024;

#[derive(Default)]
struct CallThrottle {
    last: Vec<StreamingCall>,
    last_emit: Option<Instant>,
}

impl CallThrottle {
    fn emit(
        &mut self,
        next: Vec<StreamingCall>,
        now: Instant,
        progress: &mut impl FnMut(Progress) -> Result<()>,
    ) -> Result<()> {
        if next.is_empty() {
            return Ok(());
        }
        let changed = self.last.len() != next.len()
            || self.last.iter().zip(&next).any(|(a, b)| {
                a.index != b.index
                    || a.name != b.name
                    || a.name_ready != b.name_ready
                    || a.target != b.target
            });
        let should_emit = match self.last_emit {
            None => true,
            Some(_) if changed => true,
            Some(previous) => {
                let prev_bytes: usize = self.last.iter().map(|c| c.bytes).sum();
                let next_bytes: usize = next.iter().map(|c| c.bytes).sum();
                next_bytes != prev_bytes
                    && (now.saturating_duration_since(previous) >= CALL_THROTTLE
                        || next_bytes.abs_diff(prev_bytes) >= CALL_BYTE_STEP)
            }
        };
        if should_emit {
            self.last.clone_from(&next);
            self.last_emit = Some(now);
            progress(Progress::Calling(next))?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn read(
    reader: impl BufRead,
    api: Api,
    emit: impl FnMut(&str, Usage) -> Result<()>,
) -> Result<Reply> {
    let mut emit = emit;
    read_with_calls(
        reader,
        api,
        &mut Calls::default(),
        |text, usage, _| emit(text, usage),
        |_| Ok(()),
    )
}

pub(super) fn read_with_calls(
    reader: impl BufRead,
    api: Api,
    calls: &mut Calls,
    mut emit: impl FnMut(&str, Usage, u64) -> Result<()>,
    mut progress: impl FnMut(Progress) -> Result<()>,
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
    let mut content = StreamingEstimator::default();
    let mut reasoning = StreamingEstimator::default();
    let mut arguments = StreamingEstimator::default();
    let mut throttle = CallThrottle::default();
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
                &chunk["error"]["code"],
                &chunk["response"]["error"]["code"],
                &chunk["code"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("Incomplete response");
            if super::retry::stream_error(&chunk, reason) {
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
        let mut call_updated = false;
        let before = reasoning.tokens() + arguments.tokens();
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
                if let Some(text) = part["reasoning_content"]
                    .as_str()
                    .or_else(|| part["reasoning"].as_str())
                {
                    reasoning.consume(text);
                }
                if let Some(items) = part["tool_calls"].as_array() {
                    for item in items {
                        if let Some(fragment) = item["function"]["arguments"].as_str() {
                            arguments.consume(fragment);
                        }
                    }
                }
                call_updated = calls.chat_delta(part);
                part["content"]
                    .as_str()
                    .or_else(|| part["refusal"].as_str())
            }
            Api::Responses => match kind {
                "response.output_text.delta" | "response.refusal.delta" => chunk["delta"].as_str(),
                "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                    reasoning.consume(chunk["delta"].as_str().unwrap_or_default());
                    None
                }
                "response.output_item.added" => {
                    call_updated = calls.response_item_added(&chunk);
                    None
                }
                "response.function_call_arguments.delta" => {
                    arguments.consume(chunk["delta"].as_str().unwrap_or_default());
                    call_updated = calls.response_arguments_delta(&chunk);
                    None
                }
                "response.function_call_arguments.done" => {
                    call_updated = calls.response_arguments_done(&chunk);
                    None
                }
                "response.output_item.done" => {
                    // Compatible endpoints may omit output_item.added and the final output array.
                    call_updated = calls.response_item_added(&chunk);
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
        content.consume(text);
        let hidden = reasoning.tokens() + arguments.tokens();
        let grew = !text.is_empty() || hidden != before;
        if grew || usage != Usage::default() {
            // A previous output snapshot no longer covers newly arrived text.
            if grew {
                reply.usage.output = None;
                reply.usage.total = None;
            }
            reply.usage.merge(usage);
            reply.text.push_str(text);
            emit(text, reply.usage, content.tokens() + hidden)?;
        }
        if call_updated {
            throttle.emit(calls.streaming_calls(), Instant::now(), &mut progress)?;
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
        super::EMPTY_REPLY
    );
    if reply.usage.output.is_none() {
        reply.estimate.output =
            Some(StreamingEstimator::text(&reply.text) + reasoning.tokens() + arguments.tokens());
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn stream_retry_requires_a_transient_error_without_permanent_failure() {
        for (data, retry) in [
            (r#"{"error":"after_output"}"#, true),
            (r#"{"error":{"code":"after_output"}}"#, true),
            (r#"{"type":"error","message":"idle timeout"}"#, true),
            (r#"{"error":{"type":"idle_timeout"}}"#, true),
            (
                r#"{"type":"response.failed","response":{"error":{"code":"upstream_timeout"}}}"#,
                true,
            ),
            (
                r#"{"type":"error","error":{"type":"riksarouter","code":"upstream_broke","message":"broke_after_output"}}"#,
                true,
            ),
            (
                r#"{"error":{"message":"unexpected after_output field"}}"#,
                false,
            ),
            (
                r#"{"error":{"message":"after_output","type":"invalid_request_error"}}"#,
                false,
            ),
            (r#"{"error":{"code":"after_output"},"status":401}"#, false),
            (
                r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
                false,
            ),
        ] {
            let stream = format!("data: {data}\n\n");
            let error = read(stream.as_bytes(), Api::Responses, |_, _| Ok(()))
                .err()
                .unwrap();
            assert_eq!(
                super::super::retry::delay(&error, 1).is_some(),
                retry,
                "{data}"
            );
        }
    }

    #[test]
    fn streaming_counts_reasoning_and_arguments_without_showing_them() {
        let sse = r#"data: {"choices":[{"delta":{"reasoning_content":"a b"}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"test","arguments":"{}"}}]}}]}

data: {"choices":[{"delta":{"content":"hello"}}]}

data: {"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":8}}

data: [DONE]

"#;
        let mut events = Vec::new();
        let reply = read_with_calls(
            sse.as_bytes(),
            Api::ChatCompletions,
            &mut Calls::default(),
            |text, usage, tokens| {
                events.push((text.to_owned(), usage.output, tokens));
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            events,
            [
                ("".into(), None, 2),
                ("".into(), None, 3),
                ("hello".into(), None, 5),
                ("".into(), Some(8), 5)
            ]
        );
        assert_eq!(reply.text, "hello");
        assert_eq!(reply.usage.output, Some(8));
        assert_eq!(reply.estimate.output, None);
    }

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

    #[test]
    fn streaming_calls_throttle_and_propagate_errors() {
        // Deterministic throttle check: immediate on new slot/name/target,
        // suppressed on small byte-only updates, flushed at >= 1024 B or >= 100 ms.
        let mut throttle = CallThrottle::default();
        let mut emitted = 0usize;
        let t0 = Instant::now();
        let call = |index, name: &str, name_ready, target: &str, bytes| StreamingCall {
            index,
            name: name.into(),
            name_ready,
            target: target.into(),
            bytes,
        };
        let mut send = |items, now| {
            throttle
                .emit(items, now, &mut |_| {
                    emitted += 1;
                    Ok(())
                })
                .unwrap();
            emitted
        };
        assert_eq!(send(vec![], t0), 0);
        assert_eq!(send(vec![call(0, "wr", false, "", 0)], t0), 1);
        assert_eq!(
            send(
                vec![call(0, "write", true, "a.rs", 20)],
                t0 + Duration::from_millis(5),
            ),
            2
        );
        // Small byte-only update inside throttle window is suppressed.
        assert_eq!(
            send(
                vec![call(0, "write", true, "a.rs", 500)],
                t0 + Duration::from_millis(20),
            ),
            2
        );
        // Reaching >= 1024 new bytes flushes immediately.
        assert_eq!(
            send(
                vec![call(0, "write", true, "a.rs", 1100)],
                t0 + Duration::from_millis(30),
            ),
            3
        );
        // Reaching >= 100 ms flushes a small byte delta.
        assert_eq!(
            send(
                vec![call(0, "write", true, "a.rs", 1120)],
                t0 + Duration::from_millis(130),
            ),
            4
        );
        // Identical snapshot (same bytes) does not emit even after 100 ms.
        assert_eq!(
            send(
                vec![call(0, "write", true, "a.rs", 1120)],
                t0 + Duration::from_millis(300),
            ),
            4
        );
        // New slot flushes immediately.
        assert_eq!(
            send(
                vec![
                    call(0, "write", true, "a.rs", 1120),
                    call(1, "read", true, "b.rs", 16),
                ],
                t0 + Duration::from_millis(305),
            ),
            5
        );

        // End-to-end Responses stream emits Calling without populating calls.pending()
        // until output_item.done / response.completed, and never emits empty Calling.
        let responses_sse = concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"c_1\",\"name\":\"write\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"src/a.rs\\\",\\\"content\\\":\\\"hi\\\"\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"path\\\":\\\"src/a.rs\\\",\\\"content\\\":\\\"hi\\\"}\"}\n\n",
        );
        let mut calls = Calls::default();
        let mut seen = Vec::new();
        let err = read_with_calls(
            responses_sse.as_bytes(),
            Api::Responses,
            &mut calls,
            |_, _, _| Ok(()),
            |event| {
                seen.push(event);
                Ok(())
            },
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("ended before completion"));
        assert!(!calls.pending());
        assert!(seen.iter().all(|event| match event {
            Progress::Calling(items) => !items.is_empty(),
            _ => false,
        }));
        assert_eq!(
            seen,
            vec![
                Progress::Calling(vec![call(0, "write", true, "", 0)]),
                Progress::Calling(vec![call(0, "write", true, "src/a.rs", 33)]),
            ]
        );

        // Empty tool_calls object never emits Calling(vec![]), and errors abort immediately.
        let chat_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        let mut events = 0usize;
        let abort = read_with_calls(
            chat_sse.as_bytes(),
            Api::ChatCompletions,
            &mut Calls::default(),
            |_, _, _| Ok(()),
            |_| {
                events += 1;
                anyhow::bail!("cancelled")
            },
        )
        .err()
        .unwrap();
        assert_eq!(events, 1);
        assert!(abort.to_string().contains("cancelled"));
    }

    fn preview_stream(api: Api, events: &[Value]) -> (Vec<Vec<StreamingCall>>, Vec<StreamingCall>) {
        let sse: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let mut calls = Calls::default();
        let mut snapshots = Vec::new();
        read_with_calls(
            sse.as_bytes(),
            api,
            &mut calls,
            |_, _, _| Ok(()),
            |event| {
                if let Progress::Calling(items) = event {
                    snapshots.push(items);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(calls.pending());
        (snapshots, calls.streaming_calls())
    }

    fn assert_parallel_previews(items: &[StreamingCall], write: &str, exec: &str) {
        assert_eq!(items.len(), 2);
        for (i, name, target, args) in [
            (0, "write", "src/a.rs", write),
            (1, "exec", "echo hi", exec),
        ] {
            let call = &items[i];
            assert_eq!(call.index, i as u64);
            assert_eq!(call.name, name);
            assert_eq!(call.target, target);
            assert_eq!(call.bytes, args.len());
        }
    }

    #[test]
    fn responses_preview_recovers_without_output_item_added() {
        use serde_json::json;

        let write = r#"{"path":"src/a.rs","content":"hi"}"#;
        let exec = r#"{"command":"echo hi"}"#;
        let events = [
            json!({"type":"response.function_call_arguments.delta","output_index":0,
                "item_id":"fc_1","delta":&write[..write.len()-1]}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,
                "item_id":"fc_2","delta":&exec[..exec.len()-1]}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_1",
                "delta":"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":1,
                "item_id":"fc_2","name":"exec","arguments":exec}),
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"function_call","id":"fc_1","call_id":"call_1",
                    "name":"write","arguments":write}}),
            json!({"type":"response.output_item.done","output_index":1,
                "item":{"type":"function_call","id":"fc_2","call_id":"call_2",
                    "name":"exec","arguments":exec}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ];
        let (snapshots, _) = preview_stream(Api::Responses, &events);
        let first = &snapshots[0];
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].index, 0);
        assert!(!first[0].name_ready);
        assert_eq!((first[0].name.as_str(), first[0].target.as_str()), ("", ""));
        assert!(first[0].bytes > 0);
        assert!(snapshots.iter().all(|items| items.len() <= 2));
        assert_parallel_previews(snapshots.last().unwrap(), write, exec);

        // Some endpoints send only the two output_item.done events and completion.
        let (done_only, _) = preview_stream(Api::Responses, &events[4..]);
        assert_parallel_previews(done_only.last().unwrap(), write, exec);
    }

    #[test]
    fn chat_interleaved_parallel_previews_stay_separate() {
        use serde_json::json;

        let write = r#"{"path":"src/a.rs","content":"hi"}"#;
        let exec = r#"{"command":"echo hi"}"#;
        let events = [
            json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c0","function":{"name":"write",
                    "arguments":&write[..write.len()-1]}},
                {"index":1,"id":"c1","function":{"name":"exec",
                    "arguments":&exec[..exec.len()-1]}}
            ]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[
                {"index":1,"function":{"arguments":"}"}}
            ]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"}"}}
            ]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ];
        let (snapshots, preview) = preview_stream(Api::ChatCompletions, &events);
        assert_eq!(snapshots.last().unwrap().len(), 2);
        assert_parallel_previews(&preview, write, exec);
    }
}
