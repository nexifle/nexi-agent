use crate::config::Provider;
use crate::usage::{Reply, Usage};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{env, time::Duration};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Api {
    ChatCompletions,
    Responses,
}

pub struct Image(String);

impl Image {
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        let mime = match data {
            [137, 80, 78, 71, 13, 10, 26, 10, ..] => "image/png",
            [255, 216, 255, ..] => "image/jpeg",
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
            _ if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => "image/webp",
            _ => bail!("Format gambar harus PNG, JPEG, GIF, atau WebP"),
        };
        Ok(Self(format!(
            "data:{mime};base64,{}",
            STANDARD.encode(data)
        )))
    }
}

pub enum Message {
    User { text: String, images: Vec<Image> },
    Assistant(String),
}

impl Api {
    fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat/completions",
            Self::Responses => "responses",
        }
    }

    fn message(self, message: &Message) -> Value {
        match message {
            Message::Assistant(text) => json!({"role":"assistant", "content":text}),
            Message::User { text, images } if images.is_empty() => {
                json!({"role":"user","content":text})
            }
            Message::User { text, images } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(match self {
                        Self::ChatCompletions => json!({"type":"text","text":text}),
                        Self::Responses => json!({"type":"input_text","text":text}),
                    });
                }
                for Image(url) in images {
                    content.push(match self {
                        Self::ChatCompletions => {
                            json!({"type":"image_url","image_url":{"url":url}})
                        }
                        Self::Responses => {
                            json!({"type":"input_image","image_url":url,"detail":"auto"})
                        }
                    });
                }
                json!({"role":"user","content":content})
            }
        }
    }

    fn request(self, model: &str, history: &[Message]) -> Value {
        let messages: Vec<_> = history.iter().map(|m| self.message(m)).collect();
        match self {
            Self::ChatCompletions => json!({"model":model,"messages":messages}),
            Self::Responses => json!({"model":model,"input":messages,"store":false}),
        }
    }

    fn reply(self, body: &Value) -> Result<String> {
        if let Some(error) = body["error"]["message"].as_str() {
            bail!("{error}");
        }
        let text = match self {
            Self::ChatCompletions => {
                let choice = &body["choices"][0];
                ensure!(
                    choice["finish_reason"] != "length",
                    "Jawaban terpotong oleh batas token"
                );
                let message = &choice["message"];
                message["content"]
                    .as_str()
                    .or_else(|| message["refusal"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            }
            Self::Responses => {
                if let Some(status) = body["status"].as_str() {
                    ensure!(
                        status == "completed",
                        "Status Responses API: {status} ({})",
                        body["incomplete_details"]["reason"]
                    );
                }
                let mut parts = Vec::new();
                for item in body["output"].as_array().context("Respons tanpa output")? {
                    if item["type"] != "message" {
                        continue;
                    }
                    for part in item["content"].as_array().context("Pesan tanpa content")? {
                        match part["type"].as_str() {
                            Some("output_text") => {
                                parts.push(part["text"].as_str().context("Teks tidak valid")?)
                            }
                            Some("refusal") => {
                                parts.push(part["refusal"].as_str().context("Refusal tidak valid")?)
                            }
                            _ => {}
                        }
                    }
                }
                parts.join("\n")
            }
        };
        ensure!(!text.trim().is_empty(), "Provider tidak mengembalikan teks");
        Ok(text)
    }
}

pub struct Llm {
    http: Client,
    endpoint: Url,
    key: Option<String>,
    api: Api,
    model: String,
    pub effort: Option<String>,
}

impl Llm {
    pub fn new(provider: &Provider, model: &str) -> Result<Self> {
        let key = provider
            .api_key_env
            .as_ref()
            .map(|name| {
                env::var(name)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .with_context(|| format!("Variabel {name} belum diisi"))
            })
            .transpose()?;
        let base = Url::parse(&provider.base_url)?;
        ensure!(
            matches!(base.scheme(), "http" | "https")
                && base.query().is_none()
                && base.fragment().is_none(),
            "base_url tidak valid"
        );
        let endpoint = Url::parse(&format!(
            "{}/{}",
            base.as_str().trim_end_matches('/'),
            provider.api.path()
        ))?;
        let http = Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            http,
            endpoint,
            key,
            api: provider.api,
            model: model.to_owned(),
            effort: provider
                .settings
                .get(model)
                .and_then(|s| s.reasoning_effort.clone()),
        })
    }

    pub fn complete(&self, history: &[Message]) -> Result<Reply> {
        let mut request = self.http.post(self.endpoint.clone());
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let mut body = self.api.request(&self.model, history);
        if let Some(effort) = &self.effort {
            match self.api {
                Api::Responses => body["reasoning"] = json!({"effort":effort}),
                Api::ChatCompletions => body["reasoning_effort"] = json!(effort),
            }
        }
        let response = request.json(&body).send()?;
        let status = response.status();
        if !status.is_success() {
            let body = response.json::<Value>().unwrap_or_default();
            let message = body["error"]["message"]
                .as_str()
                .unwrap_or("Permintaan gagal");
            bail!("HTTP {status}: {message}");
        }
        let body: Value = response.json()?;
        Ok(Reply {
            text: self.api.reply(&body)?,
            usage: Usage::parse(&body["usage"]),
            effort: body["reasoning"]["effort"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| self.effort.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Response, Server};

    fn exchange(api: &str, path: &str, reply: Value) -> Value {
        let server = Server::http("127.0.0.1:0").unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "base_url":format!("http://{}/v1/", server.server_addr()),
            "api":api,"models":["test"],"settings":{"test":{"reasoning_effort":"medium"}}
        }))
        .unwrap();
        let mut client = Llm::new(&provider, "test").unwrap();
        client.key = Some("test-key".into());
        let worker = std::thread::spawn(move || {
            client.complete(&[
                Message::User {
                    text: "awal".into(),
                    images: vec![],
                },
                Message::Assistant("jawab".into()),
                Message::User {
                    text: "lihat".into(),
                    images: vec![
                        Image::from_bytes(b"GIF89a").unwrap(),
                        Image::from_bytes(&[255, 216, 255]).unwrap(),
                    ],
                },
            ])
        });
        let mut req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(req.url(), path);
        assert_eq!(req.method().as_str(), "POST");
        assert!(
            req.headers()
                .iter()
                .any(|h| h.field.equiv("Authorization") && h.value.as_str() == "Bearer test-key")
        );
        let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        req.respond(Response::from_string(reply.to_string()))
            .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "satu\ndua");
        assert_eq!(body["model"], "test");
        if api == "chat-completions" {
            assert_eq!(body["reasoning_effort"], "medium");
        }
        body
    }

    #[test]
    fn chat_completions() {
        let body = exchange(
            "chat-completions",
            "/v1/chat/completions",
            json!({
                "choices":[{"message":{"content":"satu\ndua"}}]
            }),
        );
        assert_eq!(
            body["messages"][1],
            json!({"role":"assistant","content":"jawab"})
        );
        assert_eq!(
            body["messages"][2]["content"],
            json!([
                {"type":"text","text":"lihat"},
                {"type":"image_url","image_url":{"url":"data:image/gif;base64,R0lGODlh"}},
                {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/"}}
            ])
        );
    }

    #[test]
    fn responses() {
        let body = exchange(
            "responses",
            "/v1/responses",
            json!({
                "status":"completed","output":[{"type":"reasoning"},{"type":"message","content":[
                    {"type":"output_text","text":"satu"},{"type":"output_text","text":"dua"}
                ]}]
            }),
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(
            body["input"][1],
            json!({"role":"assistant","content":"jawab"})
        );
        assert_eq!(
            body["input"][2]["content"],
            json!([
                {"type":"input_text","text":"lihat"},
                {"type":"input_image","image_url":"data:image/gif;base64,R0lGODlh","detail":"auto"},
                {"type":"input_image","image_url":"data:image/jpeg;base64,/9j/","detail":"auto"}
            ])
        );
    }

    #[test]
    fn rejects_invalid_input_and_failed_responses() {
        assert!(Image::from_bytes(b"not an image").is_err());
        assert!(
            Api::Responses
                .reply(&json!({"status":"incomplete"}))
                .is_err()
        );
        assert!(
            Api::ChatCompletions
                .reply(&json!({"error":{"message":"failure"}}))
                .is_err()
        );
    }
}
