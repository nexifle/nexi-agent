//! Model-facing shell tools. Only the host supplies the command owner and resolves cwd.
use super::{Tools, Workspace};
use crate::commands::{
    Info, Status,
    log::{InlineRead, LogRead, LogSearch, MAX_OUTPUT_LIMIT, MAX_SEARCH_MATCHES, READ_LIMIT},
};
use anyhow::{Context, Result, ensure};
use rust_agent_tool::{ToolError, ToolOutput, ToolSpec};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Matching lines returned when a search does not ask for more.
const DEFAULT_MATCHES: usize = 50;
/// Smallest output budget a rendered result may shrink to. A control byte
/// expands four-fold when escaped, so this keeps even worst-case escaping
/// inside the smallest configured cap.
const MIN_BODY: usize = 512;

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
            "Read captured output without waiting. Byte offsets are relative to retained logs; use next_offset to continue a forward read. With query, list the lines that contain it, oldest first, each with the byte offset of its line.",
            object(
                json!({
                    "command_id":id,
                    "offset":{"type":"integer","minimum":0,"default":0,"description":"Bytes to skip from the start, or from the end with tail=true."},
                    "limit":{"type":"integer","minimum":1,"maximum":MAX_OUTPUT_LIMIT,"default":READ_LIMIT,"description":"Maximum bytes to return, up to the configured result limit."},
                    "tail":{"type":"boolean","default":false,"description":"Read the latest bytes instead of the earliest."},
                    "query":{"type":"string","minLength":1,"description":"Literal text to find instead of a page; takes no offset, limit or tail."},
                    "max_matches":{"type":"integer","minimum":1,"maximum":MAX_SEARCH_MATCHES,"default":DEFAULT_MATCHES,"description":"Most matching lines to return with query. A longer line is matched on its first 64 KiB and shown from its first 400 bytes."}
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

/// Makes captured bytes safe to place in model context: control bytes become
/// visible escapes, so a terminal escape sequence cannot act through the
/// model's text. Newlines and tabs stay as they are. Reports whether anything
/// changed, so the result can say the text is not literal output.
fn model_safe(text: &str) -> (String, bool) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let escapes =
        |c: char| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}') && c != '\n' && c != '\t';
    if !text.chars().any(escapes) {
        return (text.to_owned(), false);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if escapes(c) {
            let code = c as usize;
            out.push_str("\\x");
            out.push(HEX[(code >> 4) & 0xf] as char);
            out.push(HEX[code & 0xf] as char);
        } else {
            out.push(c);
        }
    }
    (out, true)
}

fn rotation_notice(discarded: u64) -> String {
    if discarded == 0 {
        return String::new();
    }
    format!("\n[Log rotated: the first {discarded} bytes are no longer available.]")
}

fn truncation_notice(info: &Info, paths: &[std::path::PathBuf]) -> String {
    let paths: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
    format!(
        "\n[Output truncated. Use command_output with command_id={} or read the retained logs (oldest first): {}]",
        info.id,
        json!(paths)
    )
}

/// One page of a command log, with the offsets that page it and whether the
/// text was escaped.
fn with_page(info: &Info, page: &LogRead, output: &str, escaped: bool) -> String {
    let mut data = metadata(info);
    data["offset"] = json!(page.offset);
    data["next_offset"] = json!(page.next_offset);
    data["total"] = json!(page.total);
    data["truncated"] = json!(page.truncated);
    data["retained_from"] = json!(page.discarded);
    data["complete"] = json!(!page.truncated && page.discarded == 0);
    if escaped {
        data["escaped"] = json!(true);
    }
    if page.discarded != 0 {
        data["discarded_bytes"] = json!(page.discarded);
    }
    let mut result = format!("{data}\n{output}");
    if page.truncated {
        result.push_str(&truncation_notice(info, &page.paths));
    }
    result.push_str(&rotation_notice(page.discarded));
    result
}

/// One model-facing result for a command: the oldest bytes, the offsets of the
/// gap, then the newest bytes.
fn with_inline(info: &Info, view: &InlineRead, head: &str, tail: &str, escaped: bool) -> String {
    let mut data = metadata(info);
    data["offset"] = json!(0);
    data["next_offset"] = json!(view.head_end);
    data["total"] = json!(view.total);
    data["truncated"] = json!(view.truncated);
    data["retained_from"] = json!(view.discarded);
    data["complete"] = json!(!view.truncated && view.discarded == 0);
    if escaped {
        data["escaped"] = json!(true);
    }
    if view.omitted() != 0 {
        data["tail_offset"] = json!(view.tail_start);
        data["omitted_bytes"] = json!(view.omitted());
    }
    if view.discarded != 0 {
        data["discarded_bytes"] = json!(view.discarded);
    }
    let mut result = format!("{data}\n{head}");
    if view.omitted() != 0 {
        result.push_str(&format!(
            "\n[... {} bytes omitted; command_output with command_id={} and offset={} reads them, tail=true the newest bytes ...]\n{tail}",
            view.omitted(),
            info.id,
            view.head_end
        ));
    } else if !tail.is_empty() {
        result.push('\n');
        result.push_str(tail);
    }
    if view.truncated {
        result.push_str(&truncation_notice(info, &view.paths));
    }
    result.push_str(&rotation_notice(view.discarded));
    result
}

/// Lines a search found, each after the byte offset of its line start.
fn with_search(info: &Info, found: &LogSearch, query: &str) -> String {
    let mut data = metadata(info);
    data["query"] = json!(query);
    data["matches"] = json!(found.matches.len());
    data["more_matches"] = json!(found.more);
    data["total"] = json!(found.total);
    data["retained_from"] = json!(found.discarded);
    if found.discarded != 0 {
        data["discarded_bytes"] = json!(found.discarded);
    }
    let mut result = data.to_string();
    for line in &found.matches {
        let (text, _) = model_safe(&line.line);
        result.push_str(&format!("\n{}\t{text}", line.offset));
    }
    if found.more {
        result.push_str(&format!(
            "\n[{} matches shown; more exist. Raise max_matches (up to {MAX_SEARCH_MATCHES}) or page from an offset.]",
            found.matches.len()
        ));
    }
    let paths: Vec<_> = found.paths.iter().map(|p| p.to_string_lossy()).collect();
    result.push_str(&format!(
        "\n[Retained log files, oldest first: {}]",
        json!(paths)
    ));
    result.push_str(&rotation_notice(found.discarded));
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
                let query = arg::<String>(input, "query")?;
                if let Some(query) = &query {
                    ensure!(!query.trim().is_empty(), "Expected a non-empty query");
                    ensure!(
                        input.get("offset").is_none()
                            && input.get("limit").is_none()
                            && input.get("tail").is_none(),
                        "query cannot be combined with offset, limit or tail"
                    );
                } else {
                    ensure!(
                        input.get("max_matches").is_none(),
                        "max_matches needs a query"
                    );
                }
                let text = match query.as_deref().map(str::trim) {
                    Some(query) => {
                        let max_matches = arg(input, "max_matches")?.unwrap_or(DEFAULT_MATCHES);
                        ensure!(
                            (1..=MAX_SEARCH_MATCHES).contains(&max_matches),
                            "max_matches must be between 1 and {MAX_SEARCH_MATCHES}"
                        );
                        let (info, found) =
                            self.commands.search(&owner, id()?, query, max_matches)?;
                        with_search(&info, &found, query)
                    }
                    None => {
                        let cap = self.commands.output_limit();
                        let limit = arg(input, "limit")?.unwrap_or(cap);
                        ensure!(
                            (1..=cap).contains(&limit),
                            "limit must be between 1 and {cap}"
                        );
                        self.page_text(
                            &owner,
                            id()?,
                            arg(input, "offset")?.unwrap_or(0),
                            limit,
                            arg(input, "tail")?.unwrap_or(false),
                        )?
                    }
                };
                return Ok((ToolOutput::text(text), None));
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
        let limit = self.commands.output_limit();
        let text = match self.inline_text(&owner, &info, limit) {
            Ok(text) => text,
            Err(error) => {
                let (preview, _) =
                    model_safe(&info.preview[..info.preview.floor_char_boundary(limit)]);
                format!(
                    "{}\n{preview}\n[Could not read command log: {error}]",
                    metadata(&info),
                )
            }
        };
        let output = if matches!(info.status, Status::Running | Status::Completed) {
            ToolOutput::text(text)
        } else {
            ToolOutput::error_text(text)
        };
        Ok((output, info.exit_code))
    }

    /// Renders a command's output within `limit` bytes: metadata, the oldest
    /// bytes, the offsets of the gap, the newest bytes and the notices. The log
    /// budget shrinks by whatever the fixed text costs, which converges in a
    /// couple of passes because the metadata and markers barely change.
    fn inline_text(&self, owner: &str, info: &Info, limit: usize) -> Result<String> {
        let mut budget = limit;
        loop {
            let (_, view) = self.commands.inline(owner, &info.id, budget)?;
            let (head, head_escaped) = model_safe(&view.head);
            let (tail, tail_escaped) = model_safe(&view.tail);
            let text = with_inline(info, &view, &head, &tail, head_escaped || tail_escaped);
            let over = text.len().saturating_sub(limit);
            if over == 0 || budget <= MIN_BODY {
                return Ok(text);
            }
            budget = budget.saturating_sub(over).max(MIN_BODY);
        }
    }

    /// Reads one page and escapes it. A page of control bytes grows when it is
    /// escaped, so the next read asks for fewer bytes until the page fits the
    /// limit the caller asked for.
    fn page_text(
        &self,
        owner: &str,
        id: &str,
        offset: usize,
        limit: usize,
        tail: bool,
    ) -> Result<String> {
        let mut read = limit;
        loop {
            let (info, page) = self.commands.read(owner, id, offset, read, tail)?;
            let (output, escaped) = model_safe(&page.output);
            let over = output.len().saturating_sub(limit);
            if over == 0 || read <= 1 {
                return Ok(with_page(&info, &page, &output, escaped));
            }
            read = read.saturating_sub(over).max(1);
        }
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
        assert_eq!(info["total"], 40003);
        assert_eq!(info["complete"], false);
        assert_eq!(info["retained_from"], 0);

        // The result stays within the limit the tool advertises, header and
        // notices included, and both ends of the output are in it.
        assert!(
            output.content().len() <= READ_LIMIT,
            "{}",
            output.content().len()
        );
        let body = output.content().split_once('\n').unwrap().1;
        let omitted = info["omitted_bytes"].as_u64().unwrap() as usize;
        let tail_offset = info["tail_offset"].as_u64().unwrap() as usize;
        let next_offset = info["next_offset"].as_u64().unwrap() as usize;
        assert!(omitted > 0);
        assert_eq!(next_offset + omitted, tail_offset);
        assert!(body.contains("bytes omitted"));
        // The newest bytes arrive before the notices that end the result.
        assert!(
            body.split("[Output truncated")
                .next()
                .unwrap()
                .trim_end()
                .ends_with("end")
        );
        assert!(output.content().contains("Output truncated"));
        assert!(output.content().contains("read"));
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
        assert!(
            output
                .content()
                .contains(&page.paths[0].to_string_lossy().to_string())
        );

        // Every offset the result names pages the output exactly.
        let page = |args: Value| tools.call("2", "command_output", &args.to_string());
        let id = &info["command_id"];
        let last = page(json!({"command_id":id, "tail":true, "limit":3}));
        assert_eq!(header(&last)["offset"], 40000);
        assert_eq!(last.content().lines().nth(1), Some("end"));
        // The gap is paged by offset, and the pages meet the tail exactly.
        let mut offset = next_offset;
        let mut gap = String::new();
        while offset < tail_offset {
            let limit = (tail_offset - offset).min(READ_LIMIT);
            let chunk = page(json!({"command_id":id, "offset":offset, "limit":limit}));
            assert!(!chunk.is_error(), "{}", chunk.content());
            let body = chunk.content().split_once('\n').unwrap().1;
            gap.push_str(body.split("\n[Output truncated").next().unwrap());
            offset = header(&chunk)["next_offset"].as_u64().unwrap() as usize;
        }
        assert_eq!(offset, tail_offset);
        assert_eq!(gap.len(), omitted);
        assert!(gap.bytes().all(|b| b == b'0'));
        // One page cannot exceed the configured cap.
        assert!(page(json!({"command_id":id, "offset":next_offset, "limit":omitted})).is_error());
        // One default page from next_offset advances by the cap, not to the end.
        let next = page(json!({"command_id":id, "offset":next_offset}));
        assert_eq!(header(&next)["next_offset"], next_offset + READ_LIMIT);
        // The last page of the log ends with the command's last byte.
        let total = info["total"].as_u64().unwrap() as usize;
        let end = page(json!({"command_id":id, "offset":total - READ_LIMIT}));
        assert_eq!(header(&end)["next_offset"], total);
        assert!(end.content().lines().nth(1).unwrap().ends_with("end"));
        assert!(page(json!({"command_id":id,"limit":0})).is_error());
    }

    #[test]
    fn control_bytes_are_escaped_for_the_model_and_the_log_keeps_them() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let result = tools.call(
            "1",
            "exec",
            r#"{"command":"printf 'a\\033[31mred\\033[0m\\r\\nb\\n'"}"#,
        );
        assert!(!result.is_error(), "{}", result.content());
        let info = header(&result);
        assert_eq!(info["escaped"], true);
        let body = result.content().split_once('\n').unwrap().1;
        assert!(body.contains("\\x1b[31mred"), "{body}");
        assert!(body.contains("\\x0d"), "{body}");
        assert_eq!(info["truncated"], false);
        assert_eq!(info["complete"], true);
        // The retained log keeps the bytes the command wrote.
        let (_, page) = tools
            .commands
            .read(
                crate::team::ROOT_NAME,
                info["command_id"].as_str().unwrap(),
                0,
                READ_LIMIT,
                false,
            )
            .unwrap();
        assert!(page.output.contains('\u{1b}'));
        // Text without control bytes is returned verbatim and says so.
        let plain = tools.call("2", "exec", r#"{"command":"printf 'plain\n'"}"#);
        assert!(header(&plain).get("escaped").is_none());
        assert!(plain.content().ends_with("plain\n"), "{}", plain.content());
    }

    #[test]
    fn search_lists_matching_lines_with_offsets_and_pages_from_them() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let result = tools.call(
            "1",
            "exec",
            r#"{"command":"printf 'ok\nerror: one\nok\nerror: two\n'"}"#,
        );
        let id = header(&result)["command_id"].as_str().unwrap().to_owned();
        let found = tools.call(
            "2",
            "command_output",
            &json!({"command_id":id, "query":"error:"}).to_string(),
        );
        assert!(!found.is_error(), "{}", found.content());
        let info = header(&found);
        assert_eq!(info["matches"], 2);
        assert_eq!(info["more_matches"], false);
        assert_eq!(info["query"], "error:");
        let body = found.content().split_once('\n').unwrap().1;
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines[0], "3\terror: one");
        assert_eq!(lines[1], "17\terror: two");
        // The offset a match reports pages straight to that line.
        let page = tools.call(
            "3",
            "command_output",
            &json!({"command_id":id, "offset":3, "limit":10}).to_string(),
        );
        let body = page.content().split_once('\n').unwrap().1;
        assert_eq!(body.lines().next(), Some("error: one"));
        // One match at a time reports that more exist.
        let first = tools.call(
            "4",
            "command_output",
            &json!({"command_id":id, "query":"error:", "max_matches":1}).to_string(),
        );
        assert_eq!(header(&first)["matches"], 1);
        assert_eq!(header(&first)["more_matches"], true);
        assert!(first.content().contains("more exist"));
        // Paging and searching are separate shapes of one call.
        for args in [
            json!({"command_id":id, "query":"error:", "offset":0}),
            json!({"command_id":id, "query":"error:", "limit":10}),
            json!({"command_id":id, "query":"error:", "tail":true}),
            json!({"command_id":id, "query":"  "}),
            json!({"command_id":id, "max_matches":2}),
            json!({"command_id":id, "query":"error:", "max_matches":0}),
        ] {
            assert!(
                tools
                    .call("5", "command_output", &args.to_string())
                    .is_error(),
                "{args}"
            );
        }
    }

    #[test]
    fn the_configured_limit_bounds_every_result_the_registry_serves() {
        let root = tempfile::tempdir().unwrap();
        let tools = Tools::new(root.path()).unwrap();
        let limit = 4096;
        tools.commands.set_output_limit(limit);
        assert_eq!(tools.commands.output_limit(), limit);
        // A cap below the reader's floor is raised to it, not obeyed.
        tools.commands.set_output_limit(1);
        assert_eq!(tools.commands.output_limit(), 4096);
        tools.commands.set_output_limit(limit);

        let result = tools.call(
            "1",
            "exec",
            r#"{"command":"printf 'head\n'; printf '%050000d' 0; printf 'tail-marker\n'"}"#,
        );
        assert!(
            result.content().len() <= limit,
            "{}",
            result.content().len()
        );
        let info = header(&result);
        assert_eq!(info["truncated"], true);
        assert!(result.content().contains("tail-marker"));
        let id = info["command_id"].as_str().unwrap();
        let page = tools.call(
            "2",
            "command_output",
            &json!({"command_id":id, "limit":limit + 1}).to_string(),
        );
        assert!(page.is_error(), "{}", page.content());
        let page = tools.call("3", "command_output", &json!({"command_id":id}).to_string());
        assert!(!page.is_error(), "{}", page.content());
        assert!(
            page.content().len() <= limit + 512,
            "{}",
            page.content().len()
        );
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
