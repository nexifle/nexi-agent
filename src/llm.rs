use crate::config::{Provider, validate_base_url};
use crate::usage::{Reply, Usage};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Url,
    blocking::Client,
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, fmt, str::FromStr, time::Duration};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Api {
    ChatCompletions,
    Responses,
}

impl Api {
    /// Configuration spelling of this protocol (`chat-completions`, `responses`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
        }
    }
}

impl fmt::Display for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Api {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "chat-completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            other => bail!(
                "protokol tidak dikenal: '{other}' (gunakan 'chat-completions' atau 'responses')"
            ),
        }
    }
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
    headers: HeaderMap,
    api: Api,
    model: String,
    pub effort: Option<String>,
}

impl Llm {
    pub fn new(provider: &Provider, model: &str) -> Result<Self> {
        let key = match provider.api_key_env.as_ref() {
            // The environment variable always wins over an inline key, so a
            // missing or blank variable is an error even when `api_key` is set.
            Some(name) => Some(
                env::var(name)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .with_context(|| format!("Variabel {name} belum diisi"))?,
            ),
            None => provider.api_key.clone().filter(|s| !s.trim().is_empty()),
        };
        validate_base_url(&provider.base_url)?;
        let base = Url::parse(&provider.base_url)?;
        let endpoint = Url::parse(&format!(
            "{}/{}",
            base.as_str().trim_end_matches('/'),
            provider.api.path()
        ))?;
        let headers = custom_headers(provider, key.is_some())?;
        let http = Client::builder()
            .timeout(Duration::from_secs(120))
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            http,
            endpoint,
            key,
            headers,
            api: provider.api,
            model: model.to_owned(),
            effort: provider
                .settings
                .get(model)
                .and_then(|s| s.reasoning_effort.clone()),
        })
    }

    pub fn complete(&self, history: &[Message]) -> Result<Reply> {
        let mut request = self
            .http
            .post(self.endpoint.clone())
            .headers(self.headers.clone());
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

/// Headers configured on the provider, ready to be put on the wire.
///
/// A resolved API key is authoritative: a configured `Authorization` header is
/// dropped (case-insensitively) so exactly one header reaches the server.
fn custom_headers(provider: &Provider, key_resolved: bool) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in &provider.headers {
        if key_resolved && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("Nama header tidak valid: {name}"))?;
        let value = HeaderValue::from_str(value)
            .with_context(|| format!("Nilai header {name} tidak valid"))?;
        headers.insert(name, value);
    }
    Ok(headers)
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

    fn bare_provider() -> Provider {
        Provider {
            name: None,
            api: Api::ChatCompletions,
            base_url: "http://127.0.0.1:1/v1/".into(),
            api_key: None,
            api_key_env: None,
            models: vec!["test".into()],
            headers: std::collections::BTreeMap::new(),
            settings: std::collections::BTreeMap::new(),
        }
    }

    /// Sends one real `complete()` request at a loopback `tiny_http` server and
    /// returns every header that arrived on the wire as lowercased name plus
    /// verbatim value.
    fn captured_headers(provider: &Provider) -> Vec<(String, String)> {
        let server = Server::http("127.0.0.1:0").unwrap();
        let mut provider = provider.clone();
        provider.base_url = format!("http://{}/v1/", server.server_addr());
        let worker = std::thread::spawn(move || {
            Llm::new(&provider, "test")
                .unwrap()
                .complete(&[Message::User {
                    text: "hi".into(),
                    images: vec![],
                }])
        });
        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let headers = req
            .headers()
            .iter()
            .map(|h| {
                (
                    h.field.as_str().as_str().to_ascii_lowercase(),
                    h.value.as_str().to_owned(),
                )
            })
            .collect::<Vec<_>>();
        req.respond(Response::from_string(
            json!({"choices":[{"message":{"content":"ok"}}]}).to_string(),
        ))
        .unwrap();
        assert_eq!(worker.join().unwrap().unwrap().text, "ok");
        headers
    }

    fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key == &name.to_ascii_lowercase())
            .map(|(_, value)| value.as_str())
    }

    fn count_of(headers: &[(String, String)], name: &str) -> usize {
        headers
            .iter()
            .filter(|(key, _)| key == &name.to_ascii_lowercase())
            .count()
    }

    // C16
    #[test]
    fn api_from_str_and_display_round_trip() {
        assert_eq!(Api::ChatCompletions.to_string(), "chat-completions");
        assert_eq!(Api::Responses.to_string(), "responses");
        assert!(matches!(
            "chat-completions".parse::<Api>().unwrap(),
            Api::ChatCompletions
        ));
        assert!(matches!(
            "responses".parse::<Api>().unwrap(),
            Api::Responses
        ));
        assert_eq!(
            Api::ChatCompletions.to_string().parse::<Api>().unwrap(),
            Api::ChatCompletions
        );
        assert_eq!(
            Api::Responses.to_string().parse::<Api>().unwrap(),
            Api::Responses
        );
        assert_eq!(format!("{}", Api::Responses), "responses");
    }

    // C17
    #[test]
    fn api_serde_uses_kebab_case_strings() {
        assert!(matches!(
            serde_json::from_str::<Api>("\"chat-completions\"").unwrap(),
            Api::ChatCompletions
        ));
        assert!(matches!(
            serde_json::from_str::<Api>("\"responses\"").unwrap(),
            Api::Responses
        ));
        assert_eq!(
            serde_json::to_string(&Api::ChatCompletions).unwrap(),
            "\"chat-completions\""
        );
        assert_eq!(
            serde_json::to_string(&Api::Responses).unwrap(),
            "\"responses\""
        );
        let provider: Provider =
            toml::from_str("api = \"responses\"\nbase_url = \"https://x/v1\"\nmodels = [\"m\"]\n")
                .unwrap();
        assert!(matches!(provider.api, Api::Responses));
    }

    // C18
    #[test]
    fn api_from_str_rejects_unknown_protocols_with_both_values() {
        for input in [
            "Responses",
            "chat_completions",
            "bogus",
            "",
            "Chat Completions",
        ] {
            assert!(input.parse::<Api>().is_err(), "{input}");
            let error = input.parse::<Api>().unwrap_err().to_string();
            assert!(error.contains("chat-completions"), "{input}: {error}");
            assert!(error.contains("responses"), "{input}: {error}");
            if !input.is_empty() {
                assert!(error.contains(input), "{input}: {error}");
            }
        }
    }

    // C19
    #[test]
    fn llm_env_key_wins_over_inline_key() {
        // SAFETY: the variable name is unique to this test, so no other test can
        // observe or mutate it concurrently.
        unsafe { std::env::set_var("NEXI_B1_ENV_WINS", "sk-test-env-456") };
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.api_key_env = Some("NEXI_B1_ENV_WINS".into());
        let headers = captured_headers(&provider);
        // SAFETY: see above; cleaned up before asserting so a failure cannot leak it.
        unsafe { std::env::remove_var("NEXI_B1_ENV_WINS") };
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-env-456")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);
        assert!(!headers.iter().any(|(_, v)| v == "Bearer sk-test-123"));
    }

    // C20
    #[test]
    fn llm_env_key_missing_or_empty_names_the_variable() {
        // SAFETY: unique variable name owned by this test.
        unsafe { std::env::remove_var("NEXI_B1_ENV_MISSING") };
        let mut provider = bare_provider();
        provider.api_key = Some("sk-inline-789".into());
        provider.api_key_env = Some("NEXI_B1_ENV_MISSING".into());
        let error = Llm::new(&provider, "test").err().unwrap().to_string();
        assert_eq!(error, "Variabel NEXI_B1_ENV_MISSING belum diisi");
        assert!(error.contains("NEXI_B1_ENV_MISSING"), "{error}");
        assert!(!error.contains("sk-inline-789"), "{error}");

        // SAFETY: unique variable name owned by this test.
        unsafe { std::env::set_var("NEXI_B1_ENV_EMPTY", "   ") };
        provider.api_key_env = Some("NEXI_B1_ENV_EMPTY".into());
        let error = Llm::new(&provider, "test").err().unwrap().to_string();
        // SAFETY: see above; cleaned up before asserting so a failure cannot leak it.
        unsafe { std::env::remove_var("NEXI_B1_ENV_EMPTY") };
        assert!(error.contains("NEXI_B1_ENV_EMPTY"), "{error}");
    }

    // C21
    #[test]
    fn llm_inline_key_used_when_env_absent() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);

        let headers = captured_headers(&bare_provider());
        assert_eq!(count_of(&headers, "authorization"), 0);
    }

    // C22
    #[test]
    fn llm_sends_configured_custom_headers() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.headers = std::collections::BTreeMap::from([
            (
                "HTTP-Referer".to_string(),
                "https://example.com".to_string(),
            ),
            ("X-Title".to_string(), "Nexi Agent".to_string()),
        ]);
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "http-referer"),
            Some("https://example.com")
        );
        assert_eq!(header_value(&headers, "x-title"), Some("Nexi Agent"));
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
    }

    // C23
    #[test]
    fn llm_resolved_key_beats_authorization_header() {
        let mut provider = bare_provider();
        provider.api_key = Some("sk-test-123".into());
        provider.headers = std::collections::BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer bogus-key".to_string(),
        )]);
        let headers = captured_headers(&provider);
        assert_eq!(
            header_value(&headers, "authorization"),
            Some("Bearer sk-test-123")
        );
        assert_eq!(count_of(&headers, "authorization"), 1);
        assert!(!headers.iter().any(|(_, v)| v == "Bearer bogus-key"));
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
