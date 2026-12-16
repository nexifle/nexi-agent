//! Assemble a complete provider turn before allowing any side effects.
use super::{Api, tools::Tools};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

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

impl Calls {
    pub fn chat_delta(&mut self, part: &Value) -> Result<()> {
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
                ensure!(self.chat.len() <= 32, "Too many tool calls");
            }
        }
        Ok(())
    }

    pub fn finished_item(&mut self, item: &Value) {
        self.output.push(item.clone());
    }

    pub fn collect(&mut self, api: Api, body: &Value) -> Result<()> {
        match api {
            Api::ChatCompletions => self.chat_delta(&body["choices"][0]["message"])?,
            Api::Responses => {
                if let Some(items) = body["output"].as_array()
                    && !items.is_empty()
                {
                    self.output.clone_from(items);
                }
            }
        }
        Ok(())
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
        mut notify: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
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
        let mut ids = HashSet::new();
        ensure!(
            calls.len() <= 32
                && calls
                    .iter()
                    .all(|c| !c.id.is_empty() && !c.name.is_empty() && ids.insert(&c.id)),
            "Invalid or duplicate tool call"
        );
        let key = match api {
            Api::ChatCompletions => "messages",
            Api::Responses => "input",
        };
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
        let mut images = Vec::new();
        for call in calls {
            notify(&call.name)?;
            let result = tools.call(&call.id, &call.name, &call.arguments);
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
        Ok(())
    }
}

pub(super) fn definitions(api: Api, tools: &Tools) -> Value {
    Value::Array(
        tools
            .specs()
            .map(|spec| {
                let mut function = json!({
                    "name":spec.name(),
                    "description":spec.description(),
                    "parameters":spec.input_schema()
                });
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
                .run(Api::Responses, &tools, &mut body, "", |_| Ok(()))
                .is_err()
        );
        assert!(!dir.path().join("file").exists());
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
                let worker = std::thread::spawn(move || client.turn(&[], &tools, |_, _| Ok(())));
                let receive = || {
                    let mut req = server
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap()
                        .unwrap();
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    assert_eq!(body["tools"].as_array().unwrap().len(), 4);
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
                    assert_eq!(body["messages"][1]["tool_call_id"], "c1");
                    json!({"choices":[{"message":{"content":"done"}}],"usage":{"total_tokens":4}})
                } else {
                    assert_eq!(body["input"][1]["call_id"], "c1");
                    assert_eq!(body["input"][1]["type"], "function_call_output");
                    json!({"output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}],"usage":{"total_tokens":4}})
                };
                req.respond(Response::from_string(final_reply.to_string()))
                    .unwrap();
                let reply = worker.join().unwrap().unwrap();
                assert_eq!(reply.text, "done");
                assert_eq!(reply.usage.total, Some(7));
            }
        }
    }
}
