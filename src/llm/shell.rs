//! Model-facing shell tools. Only the host supplies the command owner and resolves cwd.
use super::{Tools, Workspace};
use crate::commands::{
    Info, Status,
    log::{LogRead, READ_LIMIT},
};
use anyhow::{Context, Result, ensure};
use rust_agent_tool::{ToolError, ToolOutput, ToolSpec};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub(super) fn specs() -> Result<[ToolSpec; 5], ToolError> {
    let id = json!({"type":"string", "minLength":1, "description":"The command_id returned by exec or list_commands."});
    let object = |properties: Value, required: &[&str]| {
        json!({
            "type":"object", "properties":properties, "required":required, "additionalProperties":false
        })
    };
    Ok([
        ToolSpec::new(
            "exec",
            "Run one command in a fresh /bin/sh. Prefer edit for targeted file changes. Returns status, command_id and captured output. Use background=true to return without waiting.",
            object(
                json!({
                    "command":{"type":"string","minLength":1},
                    "cwd":{"type":"string","description":"Directory inside the workspace. Defaults to the launch directory."},
                    "background":{"type":"boolean","default":false},
                    "timeout_ms":{"type":"integer","minimum":0,"description":"Wall-clock limit in ms. Default: 30000 foreground, unlimited background. Set 0 for unlimited. Moving a running command to the background keeps its original limit."}
                }),
                &["command"],
            ),
        )?,
        ToolSpec::new(
            "list_commands",
            "List background commands owned by you and your descendants, including their IDs, status and exit codes.",
            object(json!({}), &[]),
        )?,
        ToolSpec::new(
            "command_output",
            "Read captured output without waiting. Byte offsets are relative to retained logs; use next_offset to continue a forward read.",
            object(
                json!({
                    "command_id":id,
                    "offset":{"type":"integer","minimum":0,"default":0,"description":"Bytes to skip from the start, or from the end with tail=true."},
                    "limit":{"type":"integer","minimum":1,"maximum":READ_LIMIT,"default":READ_LIMIT,"description":"Maximum bytes to return."},
                    "tail":{"type":"boolean","default":false,"description":"Read the latest bytes instead of the earliest."}
                }),
                &["command_id"],
            ),
        )?,
        ToolSpec::new(
            "stop_command",
            "Stop a command and its process group.",
            object(json!({"command_id":id}), &["command_id"]),
        )?,
        ToolSpec::new(
            "wait_command",
            "Wait for a command and return status and output. Interrupting or timing out this wait does not stop the command.",
            object(
                json!({
                    "command_id":id,
                    "timeout_ms":{"type":"integer","minimum":0,"description":"Maximum wait in ms. Omit or set 0 to wait indefinitely."}
                }),
                &["command_id"],
            ),
        )?,
    ])
}

fn arg<T: DeserializeOwned>(input: &Value, field: &str) -> Result<Option<T>> {
    input
        .get(field)
        .map(|value| T::deserialize(value).with_context(|| format!("Invalid {field}")))
        .transpose()
}

fn metadata(info: &Info) -> Value {
    let mut data = json!({
        "command_id": info.id, "owner": info.owner, "cwd": info.cwd.to_string_lossy(),
        "status": info.status.to_string(), "exit_code": info.exit_code,
        "background": info.background, "user_backgrounded": info.user_backgrounded,
        "started_ms": info.started_ms, "elapsed_ms": info.elapsed_ms, "timeout_ms": info.timeout_ms,
        "pid": info.pid,
    });
    if info.user_backgrounded {
        data["notice"] = json!(
            "The user moved this command to the background. Its original timeout still applies."
        );
    }
    data
}

fn with_output(info: &Info, page: LogRead) -> String {
    let mut data = metadata(info);
    data["offset"] = json!(page.offset);
    data["next_offset"] = json!(page.next_offset);
    data["total"] = json!(page.total);
    data["truncated"] = json!(page.truncated);
    if page.discarded != 0 {
        data["discarded_bytes"] = json!(page.discarded);
    }
    let mut result = format!("{data}\n{}", page.output);
    if page.truncated {
        let paths: Vec<_> = page.paths.iter().map(|p| p.to_string_lossy()).collect();
        if page.discarded != 0 {
            result.push_str(&format!(
                "\n[Log rotated: the first {} bytes are no longer available.]",
                page.discarded
            ));
        }
        result.push_str(&format!("\n[Output truncated. Use command_output with command_id={} or read the retained logs (oldest first): {}]", info.id, json!(paths)));
    }
    result
}

impl Tools {
    pub(super) fn command_call(
        &self,
        spec: &ToolSpec,
        input: &Value,
    ) -> Result<(ToolOutput, Option<i32>)> {
        let args = input.as_object().context("Expected a JSON object")?;
        for key in args.keys() {
            ensure!(
                spec.input_schema()["properties"].get(key).is_some(),
                "Unknown argument: {key}"
            );
        }
        let owner = self.member.as_ref().map_or_else(
            || crate::team::ROOT_NAME.to_owned(),
            |member| member.command_owner(),
        );
        let id = || {
            input["command_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .context("Expected a non-empty command_id")
        };
        let info = match spec.name() {
            "exec" => {
                let command = input["command"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .context("Expected a non-empty command")?;
                let cwd = arg::<String>(input, "cwd")?;
                let directory = Workspace(self.root.clone())
                    .resolve(cwd.as_deref().unwrap_or("."))
                    .ok()
                    .filter(|path| path.is_dir())
                    .context("Use a directory inside the workspace")?;
                self.commands.run(
                    &owner,
                    command,
                    &directory,
                    arg(input, "background")?.unwrap_or(false),
                    arg(input, "timeout_ms")?,
                    self.cancel.clone(),
                )?
            }
            "list_commands" => {
                let entries: Vec<_> = self
                    .commands
                    .list(&owner)
                    .iter()
                    .map(|info| {
                        let mut data = metadata(info);
                        data["command"] = json!(info.command);
                        data
                    })
                    .collect();
                return Ok((ToolOutput::text(json!(entries).to_string()), None));
            }
            "command_output" => {
                let limit = arg(input, "limit")?.unwrap_or(READ_LIMIT);
                ensure!(
                    (1..=READ_LIMIT).contains(&limit),
                    "limit must be between 1 and {READ_LIMIT}"
                );
                let (info, page) = self.commands.read(
                    &owner,
                    id()?,
                    arg(input, "offset")?.unwrap_or(0),
                    limit,
                    arg(input, "tail")?.unwrap_or(false),
                )?;
                return Ok((ToolOutput::text(with_output(&info, page)), None));
            }
            "stop_command" => {
                let info = self.commands.stop(&owner, id()?)?;
                return Ok((ToolOutput::text(metadata(&info).to_string()), None));
            }
            "wait_command" => {
                self.commands
                    .wait(&owner, id()?, arg(input, "timeout_ms")?, &self.cancel)?
            }
            _ => unreachable!("unknown command spec"),
        };
        // Preserve the outcome even if the log became unavailable after launch.
        let text = match self.commands.read(&owner, &info.id, 0, READ_LIMIT, false) {
            Ok((_, page)) => with_output(&info, page),
            Err(error) => format!(
                "{}\n{}\n[Could not read command log: {error}]",
                metadata(&info),
                &info.preview[..info.preview.floor_char_boundary(READ_LIMIT)]
            ),
        };
        let output = if matches!(info.status, Status::Running | Status::Completed) {
            ToolOutput::text(text)
        } else {
            ToolOutput::error_text(text)
        };
        Ok((output, info.exit_code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::Ordering,
        thread,
        time::{Duration, Instant},
    };

    fn header(output: &ToolOutput) -> Value {
        serde_json::from_str(output.content().lines().next().unwrap()).unwrap()
    }

    #[test]
    fn invalid_command_arguments_and_unsafe_background_cwd_never_launch() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        std::os::unix::fs::symlink("dir", root.path().join("link")).unwrap();
        for args in [
            json!({"command":" "}),
            json!({"command":"true", "timeout_ms":-1}),
            json!({"command":"true", "timeout_ms":1.5}),
            json!({"command":"true", "background":"true"}),
            json!({"command":"true", "background":true, "cwd":"link"}),
            json!({"command":"true", "background":true, "cwd":"dir/.."}),
            json!({"command":"true", "background":true, "owner":"supervisor"}),
        ] {
            assert!(
                tools.call("1", "exec", &args.to_string()).is_error(),
                "{args}"
            );
        }
        assert_eq!(tools.call("2", "list_commands", "{}").content(), "[]");
        for tool in ["command_output", "stop_command", "wait_command"] {
            assert!(tools.call("3", tool, "{}").is_error());
            assert!(
                tools
                    .call("4", tool, r#"{"command_id":"missing"}"#)
                    .is_error()
            );
        }
    }

    #[test]
    fn command_logs_are_paged_and_foreground_status_is_preserved() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let executed = tools.execute(
            "1",
            "exec",
            r#"{"command":"printf '%040000d' 0; printf end >&2; exit 7"}"#,
            0,
        );
        let (output, exit) = (executed.output, executed.exit);
        assert!(output.is_error());
        assert_eq!(exit, Some(7));
        let info = header(&output);
        assert_eq!(info["timeout_ms"], 30_000);
        assert_eq!(info["background"], false);
        assert_eq!(info["truncated"], true);
        assert_eq!(info["next_offset"], READ_LIMIT);
        let body = output.content().split_once('\n').unwrap().1;
        assert_eq!(body.lines().next().unwrap().len(), READ_LIMIT);
        assert!(body.contains("Output truncated"));
        assert!(body.contains("read"));
        let (_, page) = tools
            .commands
            .read(
                crate::team::ROOT_NAME,
                info["command_id"].as_str().unwrap(),
                0,
                1,
                false,
            )
            .unwrap();
        assert!(body.contains(&page.paths[0].to_string_lossy().to_string()));
        let page = |args: Value| tools.call("2", "command_output", &args.to_string());
        let id = &info["command_id"];
        let last = page(json!({"command_id":id, "tail":true, "limit":3}));
        assert_eq!(header(&last)["offset"], 40000);
        assert_eq!(last.content().lines().nth(1), Some("end"));
        let next = page(json!({"command_id":id, "offset":info["next_offset"]}));
        assert_eq!(header(&next)["next_offset"], 40003);
        assert!(next.content().lines().nth(1).unwrap().ends_with("end"));
        assert!(page(json!({"command_id":id,"limit":0})).is_error());
    }

    #[test]
    fn explicit_zero_removes_foreground_timeout_and_wait_reports_background_failure() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let result = tools.call("1", "exec", r#"{"command":"true", "timeout_ms":0}"#);
        assert!(!result.is_error());
        assert!(header(&result)["timeout_ms"].is_null());
        let result = tools.call(
            "2",
            "exec",
            r#"{"command":"printf failed; exit 3", "background":true}"#,
        );
        let args = json!({"command_id":header(&result)["command_id"]});
        let executed = tools.execute("3", "wait_command", &args.to_string(), 0);
        let (wait, exit) = (executed.output, executed.exit);
        assert!(wait.is_error());
        assert_eq!(exit, Some(3));
        assert_eq!(header(&wait)["status"], Status::Failed.to_string());
        assert!(wait.content().ends_with("\nfailed"));
    }

    #[test]
    fn timing_out_or_interrupting_a_wait_leaves_the_command_running() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let start = tools.call("1", "exec", r#"{"command":"sleep 10","background":true}"#);
        let info = header(&start);
        assert_eq!(info["background"], true);
        assert!(info["timeout_ms"].is_null());
        let args = json!({"command_id":info["command_id"]});
        let wait = tools.call(
            "2",
            "wait_command",
            &json!({"command_id":info["command_id"],"timeout_ms":10}).to_string(),
        );
        assert!(!wait.is_error(), "{}", wait.content());
        assert_eq!(header(&wait)["status"], Status::Running.to_string());
        let cancel = tools.cancel.clone();
        let interrupt = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            cancel.store(true, Ordering::Release);
        });
        assert!(
            tools
                .call("3", "wait_command", &args.to_string())
                .is_error()
        );
        interrupt.join().unwrap();
        tools.cancel.store(false, Ordering::Release);
        let list = header(&tools.call("4", "list_commands", "{}"));
        assert_eq!(list[0]["command_id"], info["command_id"]);
        assert_eq!(list[0]["status"], Status::Running.to_string());
        assert!(
            !tools
                .call("5", "stop_command", &args.to_string())
                .is_error()
        );
    }

    #[test]
    fn user_promotion_returns_an_explicit_notice_and_the_existing_command_id() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let registry = tools.commands.clone();
        let promote = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while !registry.background(crate::team::ROOT_NAME) {
                assert!(Instant::now() < until, "No foreground command to promote");
                thread::sleep(Duration::from_millis(10));
            }
        });
        let executed = tools.execute(
            "1",
            "exec",
            r#"{"command":"sleep 5", "timeout_ms":7000}"#,
            0,
        );
        let (start, exit) = (executed.output, executed.exit);
        promote.join().unwrap();
        assert!(!start.is_error());
        assert_eq!(exit, None);
        let info = header(&start);
        assert_eq!(info["timeout_ms"], 7000);
        assert_eq!(info["user_backgrounded"], true);
        assert!(
            info["notice"]
                .as_str()
                .unwrap()
                .contains("user moved this command")
        );
        let args = json!({"command_id":info["command_id"]});
        assert!(
            !tools
                .call("2", "stop_command", &args.to_string())
                .is_error()
        );
    }
}
