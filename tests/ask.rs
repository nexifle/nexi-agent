//! Run the public CLI in a private home against a real loopback HTTP server.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};
use tempfile::TempDir;
use tiny_http::{Response, Server};

struct Fixture {
    home: TempDir,
    requests: Receiver<Value>,
}

fn reply(text: &str) -> String {
    json!({"choices":[{"message":{"role":"assistant","content":text}}],
        "usage":{"prompt_tokens":7,"completion_tokens":3}})
    .to_string()
}

impl Fixture {
    fn new(responses: Vec<String>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let path = home.path().join(".config/nexi-agent");
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("config.toml"),
            format!(
                r#"default_model = "mock/base"
max_retries = 0
request_timeout_secs = 5
[providers.mock]
api = "chat-completions"
base_url = "http://{}/v1"
models = ["base", "other"]
"#,
                server.server_addr()
            ),
        )
        .unwrap();
        let (tx, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for body in responses {
                let Some(mut req) = server.recv_timeout(Duration::from_secs(12)).unwrap() else {
                    return;
                };
                let request = serde_json::from_reader(req.as_reader()).unwrap();
                if tx.send(request).is_err() {
                    return;
                }
                let content = if body.starts_with("data:") {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let header: tiny_http::Header = format!("Content-Type: {content}").parse().unwrap();
                req.respond(Response::from_string(body).with_header(header))
                    .unwrap();
            }
        });
        Self { home, requests }
    }

    fn ask(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nexi"))
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env("NEXI_DISABLE_KEYCHAIN", "1")
            .arg("ask")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn request(&self) -> Value {
        self.requests.recv_timeout(Duration::from_secs(2)).unwrap()
    }
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn stdin_overrides_and_multiple_images_use_the_session_worker() {
    let f = Fixture::new(vec![reply("**done**")]);
    fs::write(f.home.path().join("test.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let out = success(f.ask(
        &[
            "--no-save",
            "--quiet",
            "--json",
            "--model",
            "other",
            "--effort=high",
            "--system",
            "Answer briefly",
            "--image",
            "test.png",
            "--image=test.png",
        ],
        "/exit\n東京",
    ));
    let result: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(result["output"], "**done**");
    assert_eq!(result["final_output"], "**done**");
    assert_eq!(result["partial"], false);
    assert_eq!(result["usage"]["total_tokens"], 10);
    assert!(result.get("subagents").is_none());
    let body = f.request();
    assert_eq!(body["model"], "other");
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["messages"][0]["content"], "Answer briefly");
    let user = &body["messages"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(user[0]["text"], "/exit\n東京");
    for i in [1, 2] {
        assert_eq!(user[i]["type"], "image_url");
    }
    assert!(
        !body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "toolbox")
    );
    assert!(!f.home.path().join(".nexi-agent/sessions").exists());
}

#[test]
fn resume_restores_previous_turn_and_quiet_still_saves() {
    let f = Fixture::new(vec![
        reply("first answer"),
        reply("second answer"),
        reply("third answer"),
    ]);
    assert_eq!(success(f.ask(&["first", "question"], "")), "first answer\n");
    let _ = f.request();
    let second = success(f.ask(&["--resume", "last", "--json", "again"], ""));
    let result: Value = serde_json::from_str(&second).unwrap();
    assert_eq!(result["usage"]["input_tokens"], 7);
    let body = f.request();
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "first answer")
    );
    assert_eq!(
        success(f.ask(
            &[
                "--resume",
                result["session_id"].as_str().unwrap(),
                "--json",
                "--quiet",
                "last"
            ],
            ""
        )),
        ""
    );
    assert!(f.request().to_string().contains("second answer"));
}

#[test]
fn events_deliver_deltas_and_one_complete_result() {
    let f = Fixture::new(vec![concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"one\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\" two\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n").into()]);
    let out = success(f.ask(&["--stream-events", "--no-save", "hello"], ""));
    let events: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[1]["text"], "one");
    assert_eq!(events[2]["text"], " two");
    assert_eq!(events.last().unwrap()["type"], "result");
    assert_eq!(events.last().unwrap()["output"], "one two");
}

#[test]
fn truncated_stream_keeps_partial_answer_and_fails() {
    let f = Fixture::new(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"unfinished\"}}]}\n\n".into(),
    ]);
    let out = f.ask(&["--json", "--no-save", "hello"], "");
    assert!(!out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["partial"], true, "{result}");
    assert_eq!(result["output"], "unfinished");
    assert_eq!(result["final_output"], "");
    assert!(!out.stderr.is_empty());
}

#[test]
fn command_timeout_is_enforced_without_limiting_the_turn() {
    let tool = json!({"choices":[{"message":{"role":"assistant","content":"Checking.","tool_calls":[{
        "type":"function", "id":"cmd", "function":{"name":"exec","arguments":json!({"command":"sleep 4","timeout_ms":0}).to_string()}
    }]}}], "usage":{"prompt_tokens":5,"completion_tokens":2}});
    let f = Fixture::new(vec![tool.to_string(), reply("Finished.")]);
    let out = success(f.ask(&["--timeout", "1", "--json", "--no-save", "check"], ""));
    let result: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(result["output"], "Checking.\n\nFinished.");
    assert_eq!(result["final_output"], "Finished.");
    assert_eq!(result["usage"]["total_tokens"], 17);
    let _ = f.request();
    let body = f.request();
    let last = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .contains("\"timeout_ms\":1000"),
        "{last}"
    );
}

#[test]
fn help_and_validation_do_not_require_a_provider() {
    let f = Fixture::new(vec![]);
    fs::remove_file(f.home.path().join(".config/nexi-agent/config.toml")).unwrap();
    let help = success(f.ask(&["--help"], ""));
    assert!(help.contains("--stream-events"));
    assert!(help.lines().all(|l| l.len() <= 80));
    for args in [
        vec![],
        vec!["--timeout", "0", "hello"],
        vec!["--no-save", "--resume", "last", "hello"],
        vec!["--effort", "wild", "hello"],
        vec!["hello"],
    ] {
        let out = f.ask(&args, "");
        assert!(!out.status.success(), "{args:?}");
        assert!(!out.stderr.is_empty());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn malformed_config_errors_do_not_print_source_lines() {
    let f = Fixture::new(vec![]);
    fs::write(
        f.home.path().join(".config/nexi-agent/config.toml"),
        "api_key = 'private-value' malformed",
    )
    .unwrap();
    let out = f.ask(&["--json", "hello"], "");
    assert!(!out.status.success());
    for bytes in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("private-value"));
    }
}

#[test]
fn waits_for_delegated_work_and_counts_only_supervisor_usage() {
    let tool = json!({"choices":[{"message":{"role":"assistant","tool_calls":[{
        "type":"function", "id":"agent", "function":{"name":"spawn_agent","arguments":json!({"name":"reviewer","task":"Review the change"}).to_string()}
    }]}}], "usage":{"prompt_tokens":5,"completion_tokens":2}});
    // Either the supervisor or the child can make the next request first.
    let f = Fixture::new(vec![
        tool.to_string(),
        reply("Noted"),
        reply("Noted"),
        reply("Final"),
    ]);
    let out = success(f.ask(&["--json", "--no-save", "delegate"], ""));
    let result: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        result["subagents"][0]["path"], "supervisor/reviewer",
        "{result}"
    );
    assert_eq!(result["subagents"][0]["status"], "Idle");
    let requests = f.requests.try_iter().count();
    assert!((3..=4).contains(&requests));
    assert_eq!(result["usage"]["total_tokens"], 7 + (requests - 2) * 10);
}
